//! NIP-5F local Unix socket signer server.
//!
//! Exposes saved `htree` signing identities over a user-only (`0600`) Unix
//! socket so tools like `ngit` can sign without duplicating keys or triggering
//! OS keychain prompts.

use anyhow::{bail, Context, Result};
use nostr::{nips::nip44, EventBuilder, JsonUtil, Keys, Kind, PublicKey, Tag, Timestamp};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

const MAX_MESSAGE_BYTES: usize = 1024 * 1024;
const ERROR_BAD_REQUEST: i64 = 1;
const ERROR_NOT_LOGGED_IN: i64 = 4;
const ERROR_UNSUPPORTED: i64 = 5;
const ERROR_INTERNAL: i64 = 10;

/// Resolves the default NIP-5F socket path (`--socket`, `$NOSTR_SIGNER_SOCKET`,
/// or `~/.local/share/nostr/signer.sock`).
pub fn default_socket_path() -> Result<PathBuf> {
    if let Some(env_path) = std::env::var_os("NOSTR_SIGNER_SOCKET").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(env_path));
    }
    let home = dirs::home_dir().context("Could not determine home directory")?;
    Ok(home.join(".local/share/nostr/signer.sock"))
}

#[derive(Clone)]
pub struct SignerKeyring {
    default_pubkey: String,
    keys_by_pubkey: HashMap<String, Keys>,
}

impl SignerKeyring {
    pub fn new(default_keys: Keys, extra_keys: Vec<Keys>) -> Self {
        let default_pubkey = default_keys.public_key().to_hex();
        let mut keys_by_pubkey = HashMap::new();
        keys_by_pubkey.insert(default_pubkey.clone(), default_keys);
        for keys in extra_keys {
            keys_by_pubkey.insert(keys.public_key().to_hex(), keys);
        }
        Self {
            default_pubkey,
            keys_by_pubkey,
        }
    }

    fn lookup(&self, account: Option<&str>) -> Option<&Keys> {
        let target = account.unwrap_or(&self.default_pubkey);
        self.keys_by_pubkey.get(target)
    }

    pub fn handle_request(&self, req: &Value) -> Value {
        let id = req.get("id").cloned().unwrap_or(Value::Null);
        let Some(method) = req.get("method").and_then(Value::as_str) else {
            return error_response(id, ERROR_BAD_REQUEST, "missing method");
        };
        let params = req
            .get("params")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);

        match method {
            "ping" => {
                let account = params.first().and_then(Value::as_str);
                if self.lookup(account).is_some() {
                    ok_response(id, json!("pong"))
                } else {
                    error_response(id, ERROR_NOT_LOGGED_IN, "account not available")
                }
            }
            "get_public_key" => ok_response(id, json!(self.default_pubkey)),
            "sign_event" => match self.handle_sign_event(params) {
                Ok(signed) => ok_response(id, signed),
                Err((code, msg)) => error_response(id, code, &msg),
            },
            "nip44_encrypt" => match self.handle_nip44(params, true) {
                Ok(text) => ok_response(id, json!(text)),
                Err((code, msg)) => error_response(id, code, &msg),
            },
            "nip44_decrypt" => match self.handle_nip44(params, false) {
                Ok(text) => ok_response(id, json!(text)),
                Err((code, msg)) => error_response(id, code, &msg),
            },
            "disconnect" => ok_response(id, json!("ok")),
            _ => error_response(
                id,
                ERROR_UNSUPPORTED,
                &format!("unsupported method: {method}"),
            ),
        }
    }

    fn handle_sign_event(&self, params: &[Value]) -> std::result::Result<Value, (i64, String)> {
        let raw_template = params
            .first()
            .ok_or_else(|| (ERROR_BAD_REQUEST, "missing event template".to_string()))?;
        let template: Value = match raw_template {
            Value::Object(_) => raw_template.clone(),
            Value::String(s) => serde_json::from_str(s).map_err(|e| {
                (
                    ERROR_BAD_REQUEST,
                    format!("invalid event template JSON: {e}"),
                )
            })?,
            _ => {
                return Err((
                    ERROR_BAD_REQUEST,
                    "event template must be object or JSON string".to_string(),
                ))
            }
        };
        let account = params.get(1).and_then(Value::as_str);
        let keys = self
            .lookup(account)
            .ok_or_else(|| (ERROR_NOT_LOGGED_IN, "account not available".to_string()))?;

        let kind_u16 = template
            .get("kind")
            .and_then(Value::as_u64)
            .and_then(|k| u16::try_from(k).ok())
            .ok_or_else(|| {
                (
                    ERROR_BAD_REQUEST,
                    "missing or invalid event kind".to_string(),
                )
            })?;
        let content = template
            .get("content")
            .and_then(Value::as_str)
            .ok_or_else(|| (ERROR_BAD_REQUEST, "missing event content".to_string()))?;
        let created_at = template
            .get("created_at")
            .and_then(Value::as_u64)
            .ok_or_else(|| {
                (
                    ERROR_BAD_REQUEST,
                    "missing or invalid created_at".to_string(),
                )
            })?;
        let raw_tags = template
            .get("tags")
            .and_then(Value::as_array)
            .ok_or_else(|| (ERROR_BAD_REQUEST, "missing event tags".to_string()))?;

        let mut tags = Vec::with_capacity(raw_tags.len());
        for raw_tag in raw_tags {
            let arr = raw_tag
                .as_array()
                .ok_or_else(|| (ERROR_BAD_REQUEST, "each tag must be an array".to_string()))?;
            let values: Vec<String> = arr
                .iter()
                .map(|v| {
                    v.as_str().map(str::to_string).ok_or_else(|| {
                        (
                            ERROR_BAD_REQUEST,
                            "tag elements must be strings".to_string(),
                        )
                    })
                })
                .collect::<std::result::Result<_, _>>()?;
            if values.is_empty() {
                continue;
            }
            let tag =
                Tag::parse(values).map_err(|e| (ERROR_BAD_REQUEST, format!("invalid tag: {e}")))?;
            tags.push(tag);
        }

        let event = EventBuilder::new(Kind::Custom(kind_u16), content)
            .tags(tags)
            .custom_created_at(Timestamp::from(created_at))
            .sign_with_keys(keys)
            .map_err(|e| (ERROR_INTERNAL, format!("failed to sign event: {e}")))?;
        serde_json::from_str(&event.as_json()).map_err(|e| {
            (
                ERROR_INTERNAL,
                format!("failed to serialize signed event: {e}"),
            )
        })
    }

    fn handle_nip44(
        &self,
        params: &[Value],
        encrypt: bool,
    ) -> std::result::Result<String, (i64, String)> {
        let peer_hex = params
            .first()
            .and_then(Value::as_str)
            .ok_or_else(|| (ERROR_BAD_REQUEST, "missing peer pubkey".to_string()))?;
        let payload = params
            .get(1)
            .and_then(Value::as_str)
            .ok_or_else(|| (ERROR_BAD_REQUEST, "missing payload".to_string()))?;
        let account = params.get(2).and_then(Value::as_str);
        let keys = self
            .lookup(account)
            .ok_or_else(|| (ERROR_NOT_LOGGED_IN, "account not available".to_string()))?;
        let peer_pk = PublicKey::from_hex(peer_hex)
            .map_err(|e| (ERROR_BAD_REQUEST, format!("invalid peer pubkey: {e}")))?;
        if encrypt {
            nip44::encrypt(keys.secret_key(), &peer_pk, payload, nip44::Version::V2)
                .map_err(|e| (ERROR_INTERNAL, format!("nip44 encrypt failed: {e}")))
        } else {
            nip44::decrypt(keys.secret_key(), &peer_pk, payload)
                .map_err(|e| (ERROR_INTERNAL, format!("nip44 decrypt failed: {e}")))
        }
    }
}

fn ok_response(id: Value, result: Value) -> Value {
    json!({ "id": id, "result": result })
}

fn error_response(id: Value, code: i64, message: &str) -> Value {
    json!({ "id": id, "error": { "code": code, "message": message } })
}

pub fn greeting_message() -> Value {
    json!({
        "name": "htree",
        "supported_methods": [
            "get_public_key",
            "sign_event",
            "nip44_encrypt",
            "nip44_decrypt",
            "ping",
            "disconnect"
        ]
    })
}

#[cfg(unix)]
pub async fn serve(socket_path: &Path, keyring: Arc<SignerKeyring>) -> Result<()> {
    use std::os::unix::fs::{DirBuilderExt, FileTypeExt, PermissionsExt};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixListener;

    if let Some(parent) = socket_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        if !parent.exists() {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(parent)
                .with_context(|| {
                    format!("Failed to create socket directory {}", parent.display())
                })?;
        }
    }

    if let Ok(meta) = std::fs::symlink_metadata(socket_path) {
        if !meta.file_type().is_socket() {
            bail!(
                "Refusing to overwrite non-socket path {}",
                socket_path.display()
            );
        }
        if std::os::unix::net::UnixStream::connect(socket_path).is_ok() {
            bail!(
                "Another signer is already listening on {}",
                socket_path.display()
            );
        }
        std::fs::remove_file(socket_path)
            .with_context(|| format!("Failed to remove stale socket {}", socket_path.display()))?;
    }

    let listener = UnixListener::bind(socket_path)
        .with_context(|| format!("Failed to bind NIP-5F socket at {}", socket_path.display()))?;
    std::fs::set_permissions(socket_path, std::fs::Permissions::from_mode(0o600))?;

    struct SocketCleanup(PathBuf);
    impl Drop for SocketCleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    let _cleanup = SocketCleanup(socket_path.to_path_buf());

    eprintln!(
        "NIP-5F signer socket listening at {}",
        socket_path.display()
    );

    let shutdown = tokio::signal::ctrl_c();
    tokio::pin!(shutdown);
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .context("Failed to install SIGTERM handler")?;

    loop {
        tokio::select! {
            _ = &mut shutdown => break,
            _ = sigterm.recv() => break,
            accept = listener.accept() => {
                let (stream, _) = accept?;
                let keyring = Arc::clone(&keyring);
                tokio::spawn(async move {
                    let (read_half, mut write_half) = stream.into_split();
                    let mut reader = BufReader::new(read_half);

                    // 1. Send NIP-5F greeting
                    let mut greeting = greeting_message().to_string();
                    greeting.push('\n');
                    if write_half.write_all(greeting.as_bytes()).await.is_err() {
                        return;
                    }

                    // 2. Read client hello
                    let mut line = Vec::new();
                    let hello = loop {
                        line.clear();
                        let Ok(n) = (&mut reader).take(MAX_MESSAGE_BYTES as u64 + 1).read_until(b'\n', &mut line).await else {
                            return;
                        };
                        if n == 0 || line.len() > MAX_MESSAGE_BYTES {
                            return;
                        }
                        if !line.trim_ascii().is_empty() {
                            break serde_json::from_slice::<Value>(&line).ok();
                        }
                    };
                    if !matches!(hello, Some(Value::Object(_))) {
                        return;
                    }

                    // 3. Handle JSON-RPC requests
                    loop {
                        line.clear();
                        let Ok(n) = (&mut reader).take(MAX_MESSAGE_BYTES as u64 + 1).read_until(b'\n', &mut line).await else {
                            return;
                        };
                        if n == 0 || line.len() > MAX_MESSAGE_BYTES {
                            return;
                        }
                        if line.trim_ascii().is_empty() {
                            continue;
                        }
                        let response = match serde_json::from_slice::<Value>(&line) {
                            Ok(req) => keyring.handle_request(&req),
                            Err(e) => error_response(Value::Null, ERROR_BAD_REQUEST, &format!("invalid JSON: {e}")),
                        };
                        let mut out = response.to_string();
                        out.push('\n');
                        if write_half.write_all(out.as_bytes()).await.is_err() {
                            return;
                        }
                    }
                });
            }
        }
    }

    Ok(())
}

#[cfg(not(unix))]
pub async fn serve(_socket_path: &Path, _keyring: Arc<SignerKeyring>) -> Result<()> {
    bail!("NIP-5F Unix socket signer is only supported on Unix platforms")
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixStream;

    #[tokio::test]
    async fn nip5f_socket_handles_ping_get_pubkey_sign_and_nip44() {
        let dir = tempfile::tempdir().unwrap();
        let sock_path = dir.path().join("signer.sock");
        let keys = Keys::generate();
        let peer = Keys::generate();
        let pubkey_hex = keys.public_key().to_hex();
        let keyring = Arc::new(SignerKeyring::new(keys.clone(), Vec::new()));

        let server_path = sock_path.clone();
        let server_task = tokio::spawn(async move {
            let _ = serve(&server_path, keyring).await;
        });

        for _ in 0..50 {
            if sock_path.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }

        let stream = UnixStream::connect(&sock_path).await.unwrap();
        let (r, mut w) = stream.into_split();
        let mut reader = BufReader::new(r);

        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        let greeting: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(greeting["name"], "htree");
        assert!(greeting["supported_methods"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m == "sign_event"));

        w.write_all(b"{\"client\":\"test\"}\n").await.unwrap();

        // ping known account
        let ping_req = json!({"id": "1", "method": "ping", "params": [pubkey_hex]});
        w.write_all(format!("{ping_req}\n").as_bytes())
            .await
            .unwrap();
        line.clear();
        reader.read_line(&mut line).await.unwrap();
        let ping_res: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(ping_res["result"], "pong");

        // ping unknown account -> error 4
        let unknown = Keys::generate().public_key().to_hex();
        let ping_bad = json!({"id": "2", "method": "ping", "params": [unknown]});
        w.write_all(format!("{ping_bad}\n").as_bytes())
            .await
            .unwrap();
        line.clear();
        reader.read_line(&mut line).await.unwrap();
        let bad_res: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(bad_res["error"]["code"], ERROR_NOT_LOGGED_IN);

        // get_public_key
        w.write_all(b"{\"id\":\"3\",\"method\":\"get_public_key\",\"params\":[]}\n")
            .await
            .unwrap();
        line.clear();
        reader.read_line(&mut line).await.unwrap();
        let pk_res: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(pk_res["result"], pubkey_hex);

        // sign_event
        let template = json!({
            "kind": 1,
            "content": "hello nip-5f",
            "tags": [["t", "hashtree"]],
            "created_at": 1_700_000_000
        });
        let sign_req = json!({"id": "4", "method": "sign_event", "params": [template, pubkey_hex]});
        w.write_all(format!("{sign_req}\n").as_bytes())
            .await
            .unwrap();
        line.clear();
        reader.read_line(&mut line).await.unwrap();
        let sign_res: Value = serde_json::from_str(&line).unwrap();
        let signed = nostr::Event::from_json(sign_res["result"].to_string()).unwrap();
        signed.verify().unwrap();
        assert_eq!(signed.pubkey, keys.public_key());
        assert_eq!(signed.content, "hello nip-5f");

        // nip44_encrypt + nip44_decrypt roundtrip
        let enc_req = json!({
            "id": "5",
            "method": "nip44_encrypt",
            "params": [peer.public_key().to_hex(), "secret payload", pubkey_hex]
        });
        w.write_all(format!("{enc_req}\n").as_bytes())
            .await
            .unwrap();
        line.clear();
        reader.read_line(&mut line).await.unwrap();
        let enc_res: Value = serde_json::from_str(&line).unwrap();
        let ciphertext = enc_res["result"].as_str().unwrap().to_string();

        let dec_req = json!({
            "id": "6",
            "method": "nip44_decrypt",
            "params": [peer.public_key().to_hex(), ciphertext, pubkey_hex]
        });
        w.write_all(format!("{dec_req}\n").as_bytes())
            .await
            .unwrap();
        line.clear();
        reader.read_line(&mut line).await.unwrap();
        let dec_res: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(dec_res["result"], "secret payload");

        server_task.abort();
    }
}
