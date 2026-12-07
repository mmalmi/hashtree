//! Crash-safe kind-30064 (`HASHTREE_ROOT_KIND`) Nostr root publisher with
//! competing-head detection and independent relay readback confirmation.

use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail, Context, Result};
use futures::{SinkExt, StreamExt};
use hashtree_cli::config::ensure_keys;
use hashtree_core::Cid;
use hashtree_nostr::{HASHTREE_LABEL, HASHTREE_ROOT_KIND};
use nostr::{Alphabet, Event, EventBuilder, Keys, Kind, PublicKey, SingleLetterTag, Tag, TagKind, Timestamp};
use serde::{Deserialize, Serialize};
use tokio_tungstenite::tungstenite::Message;

const LEGACY_ROOT_KIND: u16 = 30_078;
const RELAY_OP_TIMEOUT: Duration = Duration::from_secs(20);
const RELAY_TRANSPORT_RETRY_BACKOFF_MS: [u64; 3] = [0, 500, 1_500];
const CONFIRM_READBACK_BACKOFF_MS: [u64; 6] = [0, 300, 600, 1_000, 1_500, 2_000];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(in crate::app::nostr_index) struct PublishedHead {
    pub(in crate::app::nostr_index) event_id: String,
    pub(in crate::app::nostr_index) root: String,
    pub(in crate::app::nostr_index) created_at: u64,
    pub(in crate::app::nostr_index) confirmed_relays: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(in crate::app::nostr_index) signed_event: Option<Event>,
}

#[derive(Debug, Clone)]
pub(in crate::app::nostr_index) struct PublishConfig {
    pub(in crate::app::nostr_index) tree_name: String,
    pub(in crate::app::nostr_index) relays: Vec<String>,
    pub(in crate::app::nostr_index) min_confirmed_relays: usize,
    pub(in crate::app::nostr_index) check_competing_head: bool,
}

/// Load publisher `Keys` from `--keys-file` (extracting the `nsec1...` token and
/// zeroing the raw buffer immediately) or fall back to `htree`'s default keys.
pub(in crate::app::nostr_index) fn load_publisher_keys(keys_file: Option<&Path>) -> Result<Keys> {
    if let Some(path) = keys_file {
        let mut raw = std::fs::read(path)
            .with_context(|| format!("read publisher keys file {}", path.display()))?;
        if raw.len() > 8192 {
            raw.fill(0);
            bail!("publisher keys file exceeds 8 KiB");
        }
        let parsed = std::str::from_utf8(&raw)
            .ok()
            .and_then(|text| {
                text.split_whitespace()
                    .find(|tok| tok.starts_with("nsec1"))
                    .or_else(|| text.split_whitespace().next())
            })
            .map(Keys::parse);
        raw.fill(0);
        match parsed {
            Some(Ok(keys)) => Ok(keys),
            _ => bail!("publisher keys file does not contain a valid secret key"),
        }
    } else {
        let (keys, _) = ensure_keys().context("load default htree publisher keys")?;
        Ok(keys)
    }
}

pub(super) fn build_public_root_event(
    keys: &Keys,
    tree_name: &str,
    cid: &Cid,
    created_at: u64,
) -> Result<Event> {
    let mut tags = vec![
        Tag::identifier(tree_name.to_owned()),
        Tag::custom(
            TagKind::SingleLetter(SingleLetterTag::lowercase(Alphabet::L)),
            vec![HASHTREE_LABEL],
        ),
        Tag::custom(TagKind::Custom("hash".into()), vec![hex::encode(cid.hash)]),
    ];
    if let Some(key) = cid.key {
        tags.push(Tag::custom(
            TagKind::Custom("key".into()),
            vec![hex::encode(key)],
        ));
    }
    EventBuilder::new(Kind::Custom(HASHTREE_ROOT_KIND as u16), "")
        .tags(tags)
        .custom_created_at(Timestamp::from(created_at))
        .sign_with_keys(keys)
        .map_err(|err| anyhow!("sign kind-{HASHTREE_ROOT_KIND} root event: {err}"))
}

fn head_precedence_cmp(a: &Event, b: &Event) -> std::cmp::Ordering {
    b.created_at
        .cmp(&a.created_at)
        .then_with(|| a.id.to_hex().cmp(&b.id.to_hex()))
}

fn head_matches_cid(event: &Event, cid: &Cid) -> bool {
    if event.kind.as_u16() != HASHTREE_ROOT_KIND as u16 || !event.content.is_empty() {
        return false;
    }
    let expected_hash = hex::encode(cid.hash);
    let expected_key = cid.key.map(hex::encode);
    let mut saw_label = false;
    let mut hash_count = 0usize;
    let mut hash_matches = false;
    let mut key_count = 0usize;
    let mut key_matches = expected_key.is_none();
    for tag in event.tags.iter() {
        let slice = tag.as_slice();
        match slice.first().map(String::as_str) {
            Some("l") if slice.get(1).map(String::as_str) == Some(HASHTREE_LABEL) => {
                saw_label = true;
            }
            Some("hash") => {
                hash_count += 1;
                if slice.get(1).map(|s| s.eq_ignore_ascii_case(&expected_hash)) == Some(true) {
                    hash_matches = true;
                }
            }
            Some("key") => {
                key_count += 1;
                if let Some(ref exp) = expected_key {
                    if slice.get(1).map(|s| s.eq_ignore_ascii_case(exp)) == Some(true) {
                        key_matches = true;
                    }
                }
            }
            _ => {}
        }
    }
    let expected_key_count = usize::from(expected_key.is_some());
    saw_label
        && hash_count == 1
        && hash_matches
        && key_count == expected_key_count
        && key_matches
}

fn is_valid_head_for(event: &Event, pubkey: &PublicKey, tree_name: &str) -> bool {
    if event.pubkey != *pubkey {
        return false;
    }
    let kind_u16 = event.kind.as_u16();
    if kind_u16 != HASHTREE_ROOT_KIND as u16 && kind_u16 != LEGACY_ROOT_KIND {
        return false;
    }
    let mut d_count = 0usize;
    let mut d_matches = false;
    for tag in event.tags.iter() {
        let slice = tag.as_slice();
        if slice.first().map(String::as_str) == Some("d") {
            d_count += 1;
            if slice.get(1).map(String::as_str) == Some(tree_name) {
                d_matches = true;
            }
        }
    }
    d_count == 1 && d_matches && event.verify().is_ok()
}

async fn connect_publish_relay(
    relay: &str,
) -> Result<tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>>
{
    let mut last_err = None;
    for delay_ms in RELAY_TRANSPORT_RETRY_BACKOFF_MS {
        if delay_ms > 0 {
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
        }
        match tokio_tungstenite::connect_async(relay).await {
            Ok((ws, _)) => return Ok(ws),
            Err(err) => {
                last_err = Some(
                    anyhow::Error::new(err)
                        .context(format!("connect publish relay {relay}")),
                );
            }
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow!("connect publish relay {relay} failed")))
}

async fn query_relay_heads(
    relay: &str,
    pubkey: PublicKey,
    tree_name: &str,
) -> Result<Vec<Event>> {
    let pubkey_hex = pubkey.to_hex();
    let sub_id = format!("htree-head-{}", uuid::Uuid::new_v4().simple());
    let req = serde_json::json!([
        "REQ",
        &sub_id,
        {
            "authors": [pubkey_hex],
            "kinds": [HASHTREE_ROOT_KIND, LEGACY_ROOT_KIND],
            "#d": [tree_name],
        }
    ])
    .to_string();
    let close = serde_json::json!(["CLOSE", &sub_id]).to_string();

    let fut = async {
        let mut ws = connect_publish_relay(relay).await?;
        ws.send(Message::Text(req.into())).await?;
        let mut heads = Vec::new();
        while let Some(msg) = ws.next().await {
            let msg = msg?;
            if let Message::Text(text) = msg {
                let Ok(val) = serde_json::from_str::<serde_json::Value>(&text) else {
                    continue;
                };
                match val.get(0).and_then(|v| v.as_str()) {
                    Some("EVENT") if val.get(1).and_then(|v| v.as_str()) == Some(sub_id.as_str()) => {
                        if let Some(ev_val) = val.get(2) {
                            if let Ok(ev) = serde_json::from_value::<Event>(ev_val.clone()) {
                                if is_valid_head_for(&ev, &pubkey, tree_name) {
                                    heads.push(ev);
                                }
                            }
                        }
                    }
                    Some("EOSE") if val.get(1).and_then(|v| v.as_str()) == Some(sub_id.as_str()) => {
                        break;
                    }
                    _ => {}
                }
            }
        }
        let _ = ws.send(Message::Text(close.into())).await;
        let _ = ws.close(None).await;
        Ok::<Vec<Event>, anyhow::Error>(heads)
    };

    tokio::time::timeout(RELAY_OP_TIMEOUT, fut)
        .await
        .map_err(|_| anyhow!("query heads on {relay} timed out"))?
}

enum RelayConfirmError {
    /// Non-retryable protocol/safety rejection (explicit `OK false` or newer competing head).
    Fatal(anyhow::Error),
    /// Transient transport/connection reset or premature close; safe to retry idempotently.
    Transient(anyhow::Error),
}

async fn send_and_confirm_once(
    relay: &str,
    event: &Event,
    expected_id: &str,
    send_payload: &str,
    pubkey: PublicKey,
    tree_name: &str,
) -> std::result::Result<(), RelayConfirmError> {
    let (mut ws, _) = tokio_tungstenite::connect_async(relay)
        .await
        .with_context(|| format!("connect publish relay {relay}"))
        .map_err(RelayConfirmError::Transient)?;
    ws.send(Message::Text(send_payload.to_owned().into()))
        .await
        .map_err(|err| RelayConfirmError::Transient(err.into()))?;
    let mut ok_result: Option<(bool, String)> = None;
    while let Some(msg) = ws.next().await {
        let msg = msg.map_err(|err| RelayConfirmError::Transient(err.into()))?;
        if let Message::Text(text) = msg {
            let Ok(val) = serde_json::from_str::<serde_json::Value>(&text) else {
                continue;
            };
            if val.get(0).and_then(|v| v.as_str()) == Some("OK")
                && val.get(1).and_then(|v| v.as_str()) == Some(expected_id)
            {
                let accepted = val.get(2).and_then(|v| v.as_bool()) == Some(true);
                let reason = val
                    .get(3)
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_owned();
                ok_result = Some((accepted, reason));
                break;
            }
        }
    }
    match ok_result {
        Some((true, _)) => {}
        Some((false, reason)) => {
            let _ = ws.close(None).await;
            return Err(RelayConfirmError::Fatal(anyhow!(
                "relay rejected EVENT: {reason}"
            )));
        }
        None => {
            let _ = ws.close(None).await;
            return Err(RelayConfirmError::Transient(anyhow!(
                "relay closed before OK"
            )));
        }
    }

    // Read back the head from the same relay to confirm persistence and absence of a competing newer head.
    // Retry briefly in case a relay has slight indexing lag immediately after OK.
    let mut last_observed: Option<(String, u64)> = None;
    for (attempt, delay_ms) in CONFIRM_READBACK_BACKOFF_MS.iter().copied().enumerate() {
        if delay_ms > 0 {
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
        }
        let sub_id = format!("htree-confirm-{attempt}-{}", uuid::Uuid::new_v4().simple());
        let req_payload = serde_json::json!([
            "REQ",
            &sub_id,
            {
                "authors": [pubkey.to_hex()],
                "kinds": [HASHTREE_ROOT_KIND, LEGACY_ROOT_KIND],
                "#d": [tree_name],
            }
        ])
        .to_string();
        let close_payload = serde_json::json!(["CLOSE", &sub_id]).to_string();
        ws.send(Message::Text(req_payload.into()))
            .await
            .map_err(|err| RelayConfirmError::Transient(err.into()))?;
        let mut observed = Vec::new();
        while let Some(msg) = ws.next().await {
            let msg = msg.map_err(|err| RelayConfirmError::Transient(err.into()))?;
            if let Message::Text(text) = msg {
                let Ok(val) = serde_json::from_str::<serde_json::Value>(&text) else {
                    continue;
                };
                match val.get(0).and_then(|v| v.as_str()) {
                    Some("EVENT")
                        if val.get(1).and_then(|v| v.as_str()) == Some(sub_id.as_str()) =>
                    {
                        if let Some(ev_val) = val.get(2) {
                            if let Ok(ev) = serde_json::from_value::<Event>(ev_val.clone()) {
                                if is_valid_head_for(&ev, &pubkey, tree_name) {
                                    observed.push(ev);
                                }
                            }
                        }
                    }
                    Some("EOSE")
                        if val.get(1).and_then(|v| v.as_str()) == Some(sub_id.as_str()) =>
                    {
                        break;
                    }
                    _ => {}
                }
            }
        }
        let _ = ws.send(Message::Text(close_payload.into())).await;
        observed.sort_by(head_precedence_cmp);
        if observed.first().is_some_and(|head| head.id == event.id) {
            let _ = ws.close(None).await;
            return Ok(());
        }
        if let Some(head) = observed.first() {
            last_observed = Some((head.id.to_hex(), head.created_at.as_secs()));
            if head.created_at > event.created_at {
                let _ = ws.close(None).await;
                return Err(RelayConfirmError::Fatal(anyhow!(
                    "readback observed newer head {} (created_at={})",
                    head.id.to_hex(),
                    head.created_at.as_secs()
                )));
            }
        }
    }
    let _ = ws.close(None).await;
    Err(RelayConfirmError::Fatal(match last_observed {
        Some((id, ts)) => anyhow!("readback stayed on head {id} (created_at={ts})"),
        None => anyhow!("readback returned no matching head"),
    }))
}

async fn send_and_confirm_on_relay(
    relay: &str,
    event: &Event,
    pubkey: PublicKey,
    tree_name: &str,
) -> Result<()> {
    let expected_id = event.id.to_hex();
    let send_payload = serde_json::json!(["EVENT", event]).to_string();

    let fut = async {
        let mut last_err = None;
        for delay_ms in RELAY_TRANSPORT_RETRY_BACKOFF_MS {
            if delay_ms > 0 {
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            }
            match send_and_confirm_once(
                relay,
                event,
                &expected_id,
                &send_payload,
                pubkey,
                tree_name,
            )
            .await
            {
                Ok(()) => return Ok(()),
                Err(RelayConfirmError::Fatal(err)) => return Err(err),
                Err(RelayConfirmError::Transient(err)) => last_err = Some(err),
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow!("confirm publish on {relay} failed")))
    };

    tokio::time::timeout(RELAY_OP_TIMEOUT, fut)
        .await
        .map_err(|_| anyhow!("confirm publish on {relay} timed out"))?
}

/// Publish a signed kind-30064 root pointer for `cid` to configured relays,
/// checking for competing heads first and requiring at least
/// `config.min_confirmed_relays` independent OK + readback confirmations.
pub(in crate::app::nostr_index) async fn publish_root_pointer(
    keys: &Keys,
    config: &PublishConfig,
    cid: &Cid,
    root_text: &str,
    previous: Option<&PublishedHead>,
) -> Result<PublishedHead> {
    if config.relays.is_empty() || config.min_confirmed_relays == 0 {
        bail!("invalid publish relay configuration");
    }
    if config.relays.len() < config.min_confirmed_relays {
        bail!(
            "min_confirmed_relays ({}) exceeds configured publish relay count ({})",
            config.min_confirmed_relays,
            config.relays.len()
        );
    }

    let pubkey = keys.public_key();
    let mut max_observed_ts = previous.map_or(0u64, |prev| prev.created_at);
    let mut matching_partial_heads: Vec<Event> = Vec::new();
    let mut relay_top_heads: Vec<(String, Option<Event>)> = Vec::new();

    if config.check_competing_head {
        let mut head_futs = Vec::with_capacity(config.relays.len());
        for relay in &config.relays {
            let relay_url = relay.clone();
            let tree_name = config.tree_name.clone();
            head_futs.push(async move {
                let res = query_relay_heads(&relay_url, pubkey, &tree_name).await;
                (relay_url, res)
            });
        }
        for (relay_url, res) in futures::future::join_all(head_futs).await {
            if let Ok(mut heads) = res {
                heads.sort_by(head_precedence_cmp);
                for head in &heads {
                    let head_ts = head.created_at.as_secs();
                    let head_id = head.id.to_hex();
                    if let Some(prev) = previous {
                        if head_id != prev.event_id && head_ts >= prev.created_at {
                            if head_matches_cid(head, cid) {
                                matching_partial_heads.push(head.clone());
                            } else {
                                bail!(
                                    "competing signed head {head_id} (created_at={head_ts}) observed on {relay_url}; refusing to overwrite"
                                );
                            }
                        }
                    }
                    max_observed_ts = max_observed_ts.max(head_ts);
                }
                relay_top_heads.push((relay_url, heads.into_iter().next()));
            }
        }
    }

    // If a prior publish attempt for this exact CID already landed on one or
    // more relays (e.g. partial relay quorum or readback timeout before local
    // outbox persistence), adopt that winning signed event and complete
    // confirmation on any remaining relays instead of wedging as a competing head.
    matching_partial_heads.sort_by(head_precedence_cmp);
    let adopted_event = matching_partial_heads
        .into_iter()
        .next()
        .filter(|ev| ev.created_at.as_secs() >= max_observed_ts);

    let (event, created_at, mut confirmed_relays, relays_to_send) =
        if let Some(existing_event) = adopted_event {
            let existing_id = existing_event.id;
            let mut already_confirmed = Vec::new();
            let mut remaining = Vec::new();
            for relay_url in &config.relays {
                let top_matches = relay_top_heads
                    .iter()
                    .find(|(u, _)| u == relay_url)
                    .and_then(|(_, top)| top.as_ref())
                    .is_some_and(|top| top.id == existing_id);
                if top_matches {
                    already_confirmed.push(relay_url.clone());
                } else {
                    remaining.push(relay_url.clone());
                }
            }
            let created_at = existing_event.created_at.as_secs();
            (existing_event, created_at, already_confirmed, remaining)
        } else {
            let now_secs = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            let created_at = now_secs.max(max_observed_ts.saturating_add(1));
            let event = build_public_root_event(keys, &config.tree_name, cid, created_at)?;
            (event, created_at, Vec::new(), config.relays.clone())
        };

    let mut failed_relays: Vec<String> = Vec::new();
    if !relays_to_send.is_empty() {
        let mut send_futs = Vec::with_capacity(relays_to_send.len());
        for relay in &relays_to_send {
            let relay_url = relay.clone();
            let tree_name = config.tree_name.clone();
            let ev_clone = event.clone();
            send_futs.push(async move {
                let res =
                    send_and_confirm_on_relay(&relay_url, &ev_clone, pubkey, &tree_name).await;
                (relay_url, res)
            });
        }
        for (relay_url, res) in futures::future::join_all(send_futs).await {
            match res {
                Ok(()) => confirmed_relays.push(relay_url),
                Err(err) => failed_relays.push(format!("{relay_url}: {err:#}")),
            }
        }
    }
    if confirmed_relays.len() < config.min_confirmed_relays {
        let details = if failed_relays.is_empty() {
            String::new()
        } else {
            format!(" ({})", failed_relays.join("; "))
        };
        bail!(
            "root publication unconfirmed: {}/{} relays confirmed (required {}){details}",
            confirmed_relays.len(),
            config.relays.len(),
            config.min_confirmed_relays
        );
    }

    Ok(PublishedHead {
        event_id: event.id.to_hex(),
        root: root_text.to_owned(),
        created_at,
        confirmed_relays,
        signed_event: Some(event),
    })
}
