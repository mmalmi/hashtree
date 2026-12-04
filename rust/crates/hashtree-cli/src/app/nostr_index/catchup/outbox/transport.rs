//! Bounded, SSRF-safe WebSocket transport and conditional NIP-77 negentropy
//! helpers for optional author write-relay supplementation.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use anyhow::{anyhow, bail, ensure, Context, Result};
use futures::{SinkExt, StreamExt};
use hashtree_nostr::{stored_event_from_nostr_sdk_event, StoredNostrEvent};
use negentropy::{Id as NegId, Negentropy, NegentropyStorageVector};
use nostr_pubsub::{is_public_ip, normalize_relay_url, CONTACT_LIST_KIND, RELAY_LIST_KIND};
use tokio::net::TcpStream;
use tokio::time::Instant;
use tokio_tungstenite::{
    client_async_tls_with_config,
    tungstenite::{protocol::WebSocketConfig, Message},
    MaybeTlsStream, WebSocketStream,
};

pub(super) type OutboxSocket = WebSocketStream<MaybeTlsStream<TcpStream>>;

const MAX_EVENT_BYTES: usize = 1024 * 1024;
const MAX_NEG_ROUNDS: usize = 16;
const NEG_FRAME_SIZE_LIMIT: u64 = 65_536;
const ID_FETCH_CHUNK_SIZE: usize = 200;
const CLOSE_TIMEOUT: Duration = Duration::from_millis(100);
const DISCOVERY_CHUNK_SIZE: usize = 64;
const MAX_DISCOVERY_EVENTS_PER_RELAY: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum NegentropySupport {
    Unknown,
    Supported,
    Unsupported,
}

#[derive(Debug)]
pub(super) enum NegOutcome {
    Reconciled(Vec<String>),
    /// Relay explicitly rejected NIP-77 (socket remains clean for immediate REQ).
    Unsupported,
    /// Relay silently ignored NEG-OPEN (caller should reconnect before REQ).
    SilentTimeout,
}

fn ws_config() -> WebSocketConfig {
    WebSocketConfig {
        max_message_size: Some(MAX_EVENT_BYTES + 4096),
        max_frame_size: Some(MAX_EVENT_BYTES + 4096),
        ..Default::default()
    }
}

/// Connect to a relay URL after validating the canonical URL and resolving DNS
/// to verify every returned IP address is globally routable (preventing SSRF
/// and TOCTOU DNS rebinding).
pub(super) async fn connect_socket(
    relay_url: &str,
    connect_timeout: Duration,
    #[cfg(test)] allow_private_for_test: bool,
) -> Result<OutboxSocket> {
    let enforce_public = {
        #[cfg(test)]
        {
            !allow_private_for_test
        }
        #[cfg(not(test))]
        {
            true
        }
    };

    let target = if enforce_public {
        normalize_relay_url(relay_url)
            .ok_or_else(|| anyhow!("outbox relay URL rejected as non-public: {relay_url}"))?
    } else {
        relay_url.to_owned()
    };

    let parsed = reqwest::Url::parse(&target).context("parse outbox relay URL")?;
    let host = parsed
        .host_str()
        .ok_or_else(|| anyhow!("outbox relay URL missing host"))?;
    let default_port = if parsed.scheme() == "wss" { 443 } else { 80 };
    let port = parsed.port().unwrap_or(default_port);

    let deadline = Instant::now() + connect_timeout;
    let addrs: Vec<_> = tokio::time::timeout_at(
        deadline,
        tokio::net::lookup_host((host.trim_matches(|c| c == '[' || c == ']'), port)),
    )
    .await
    .map_err(|_| anyhow!("outbox relay DNS lookup timed out"))?
    .context("outbox relay DNS lookup failed")?
    .collect();

    ensure!(!addrs.is_empty(), "outbox relay DNS returned no addresses");
    if enforce_public && addrs.iter().any(|addr| !is_public_ip(addr.ip())) {
        bail!("outbox relay resolved to non-public IP");
    }

    let mut last_err = None;
    let mut connected_tcp = None;
    for addr in addrs {
        match tokio::time::timeout_at(deadline, TcpStream::connect(addr)).await {
            Ok(Ok(stream)) => {
                connected_tcp = Some(stream);
                break;
            }
            Ok(Err(err)) => last_err = Some(anyhow!("TCP connect failed: {err}")),
            Err(_) => {
                bail!("outbox relay TCP connect timed out");
            }
        }
    }
    let tcp = connected_tcp.ok_or_else(|| last_err.unwrap_or_else(|| anyhow!("connect failed")))?;
    let _ = tcp.set_nodelay(true);

    let (socket, _) = tokio::time::timeout_at(
        deadline,
        client_async_tls_with_config(target.as_str(), tcp, Some(ws_config()), None),
    )
    .await
    .map_err(|_| anyhow!("outbox relay WebSocket/TLS handshake timed out"))?
    .context("outbox relay WebSocket/TLS handshake failed")?;

    Ok(socket)
}

/// Fetch `kind: 10002` and legacy `kind: 3` events for `authors` from `core_relays`
/// concurrently with one batched REQ per relay (chunked by 64 authors).
/// Best-effort: failed or slow core relays are skipped without failing discovery.
pub(super) async fn fetch_relay_lists_from_core_relays(
    core_relays: &[String],
    authors: &[String],
    timeout: Duration,
) -> Vec<nostr::Event> {
    if core_relays.is_empty() || authors.is_empty() {
        return Vec::new();
    }
    let author_set: BTreeSet<&str> = authors.iter().map(String::as_str).collect();
    let mut futs = Vec::with_capacity(core_relays.len());
    for relay in core_relays {
        futs.push(fetch_relay_lists_from_one_core_relay(
            relay,
            authors,
            &author_set,
            timeout,
        ));
    }
    let results = futures::future::join_all(futs).await;
    let mut by_id = BTreeMap::new();
    for events in results {
        for event in events {
            by_id.entry(event.id).or_insert(event);
        }
    }
    by_id.into_values().collect()
}

async fn fetch_relay_lists_from_one_core_relay(
    relay: &str,
    authors: &[String],
    author_set: &BTreeSet<&str>,
    timeout: Duration,
) -> Vec<nostr::Event> {
    let deadline = Instant::now() + timeout;
    let Ok(Ok((mut socket, _))) = tokio::time::timeout_at(
        deadline,
        tokio_tungstenite::connect_async_with_config(relay, Some(ws_config()), false),
    )
    .await
    else {
        return Vec::new();
    };

    let mut out = Vec::new();
    for (chunk_idx, chunk) in authors.chunks(DISCOVERY_CHUNK_SIZE).enumerate() {
        let sub_id = format!("outbox-rl-{chunk_idx}");
        let req = serde_json::json!([
            "REQ",
            sub_id,
            {
                "authors": chunk,
                "kinds": [RELAY_LIST_KIND, CONTACT_LIST_KIND],
                "limit": chunk.len().saturating_mul(4).min(MAX_DISCOVERY_EVENTS_PER_RELAY),
            }
        ])
        .to_string();
        if !matches!(
            tokio::time::timeout_at(deadline, socket.send(Message::Text(req))).await,
            Ok(Ok(()))
        ) {
            break;
        }
        let mut received = 0usize;
        loop {
            let next = match tokio::time::timeout_at(deadline, socket.next()).await {
                Ok(Some(Ok(msg))) => msg,
                _ => break,
            };
            let raw = match next {
                Message::Text(text) => text,
                Message::Ping(payload) => {
                    let _ = tokio::time::timeout_at(deadline, socket.send(Message::Pong(payload)))
                        .await;
                    continue;
                }
                Message::Pong(_) => continue,
                _ => break,
            };
            let Ok(value) = serde_json::from_str::<serde_json::Value>(&raw) else {
                continue;
            };
            let Some(parts) = value.as_array() else {
                continue;
            };
            if parts.get(1).and_then(|v| v.as_str()) != Some(sub_id.as_str()) {
                continue;
            }
            match parts.first().and_then(|v| v.as_str()) {
                Some("EVENT") => {
                    received += 1;
                    if received > MAX_DISCOVERY_EVENTS_PER_RELAY {
                        break;
                    }
                    if let Some(raw_event) = parts.get(2) {
                        if let Ok(event) =
                            serde_json::from_value::<nostr::Event>(raw_event.clone())
                        {
                            if matches!(
                                event.kind.as_u16(),
                                RELAY_LIST_KIND | CONTACT_LIST_KIND
                            ) && author_set.contains(event.pubkey.to_hex().as_str())
                                && event.verify().is_ok()
                            {
                                out.push(event);
                            }
                        }
                    }
                }
                Some("EOSE" | "CLOSED") => break,
                _ => {}
            }
        }
        let close_deadline = deadline.min(Instant::now() + CLOSE_TIMEOUT);
        let _ = tokio::time::timeout_at(
            close_deadline,
            socket.send(Message::Text(
                serde_json::json!(["CLOSE", sub_id]).to_string(),
            )),
        )
        .await;
    }
    out
}

/// Run a NIP-77 negentropy reconciliation against `socket` seeded with
/// `known_events`. Returns `NegOutcome::Unsupported` if the relay rejects or
/// does not understand `NEG-OPEN`, so the caller can cache that and fall back
/// immediately to plain `REQ`.
#[allow(clippy::too_many_arguments)]
pub(super) async fn reconcile_negentropy(
    socket: &mut OutboxSocket,
    sub_id: &str,
    author: &str,
    kinds: &[u16],
    since: u64,
    until: u64,
    known_events: &[StoredNostrEvent],
    deadline: Instant,
    first_reply_timeout: Duration,
) -> Result<NegOutcome> {
    let mut storage = NegentropyStorageVector::new();
    for event in known_events {
        if event.created_at < since || event.created_at > until {
            continue;
        }
        if let Ok(bytes) = hex::decode(&event.id) {
            if let Ok(arr) = <[u8; 32]>::try_from(bytes.as_slice()) {
                storage
                    .insert(event.created_at, NegId::from_byte_array(arr))
                    .map_err(|err| anyhow!("negentropy insert failed: {err}"))?;
            }
        }
    }
    storage
        .seal()
        .map_err(|err| anyhow!("negentropy seal failed: {err}"))?;
    let mut neg = Negentropy::owned(storage, NEG_FRAME_SIZE_LIMIT)
        .map_err(|err| anyhow!("negentropy init failed: {err}"))?;
    let initial_msg = neg
        .initiate()
        .map_err(|err| anyhow!("negentropy initiate failed: {err}"))?;

    let mut filter = serde_json::json!({
        "authors": [author],
        "since": since,
        "until": until,
    });
    if !kinds.is_empty() {
        filter["kinds"] = serde_json::json!(kinds);
    }
    let open_frame =
        serde_json::json!(["NEG-OPEN", sub_id, filter, hex::encode(initial_msg)]).to_string();
    tokio::time::timeout_at(deadline, socket.send(Message::Text(open_frame)))
        .await
        .map_err(|_| anyhow!("send NEG-OPEN timed out"))?
        .context("send NEG-OPEN failed")?;

    let mut have_ids = Vec::new();
    let mut need_ids = Vec::new();
    let mut rounds = 0usize;
    let first_deadline = deadline.min(Instant::now() + first_reply_timeout);

    loop {
        let step_deadline = if rounds == 0 {
            first_deadline
        } else {
            deadline
        };
        let msg = match tokio::time::timeout_at(step_deadline, socket.next()).await {
            Ok(Some(Ok(msg))) => msg,
            Ok(Some(Err(err))) => bail!("socket error during NEG-OPEN: {err}"),
            Ok(None) => bail!("socket closed during NEG-OPEN"),
            Err(_) if rounds == 0 => {
                // Many relays silently drop unknown NIP-77 frames instead of sending NEG-ERR.
                return Ok(NegOutcome::SilentTimeout);
            }
            Err(_) => bail!("negentropy reconciliation timed out"),
        };
        let raw = match msg {
            Message::Text(text) => text,
            Message::Ping(payload) => {
                let _ =
                    tokio::time::timeout_at(deadline, socket.send(Message::Pong(payload))).await;
                continue;
            }
            Message::Pong(_) => continue,
            Message::Close(_) => bail!("relay closed socket during negentropy"),
            _ => bail!("unexpected binary message during negentropy"),
        };
        let value: serde_json::Value =
            serde_json::from_str(&raw).context("invalid JSON during negentropy")?;
        let Some(parts) = value.as_array() else {
            continue;
        };
        match parts.first().and_then(|v| v.as_str()) {
            Some("NEG-MSG")
                if parts.get(1).and_then(|v| v.as_str()) == Some(sub_id)
                    && parts.len() >= 3 =>
            {
                rounds += 1;
                ensure!(rounds <= MAX_NEG_ROUNDS, "negentropy round limit exceeded");
                let msg_hex = parts[2]
                    .as_str()
                    .ok_or_else(|| anyhow!("NEG-MSG payload must be hex string"))?;
                let bytes = hex::decode(msg_hex).context("invalid NEG-MSG hex")?;
                let next_reply = neg
                    .reconcile_with_ids(&bytes, &mut have_ids, &mut need_ids)
                    .map_err(|err| anyhow!("negentropy reconcile failed: {err}"))?;
                match next_reply {
                    Some(reply) => {
                        let frame =
                            serde_json::json!(["NEG-MSG", sub_id, hex::encode(reply)]).to_string();
                        tokio::time::timeout_at(deadline, socket.send(Message::Text(frame)))
                            .await
                            .map_err(|_| anyhow!("send NEG-MSG timed out"))?
                            .context("send NEG-MSG failed")?;
                    }
                    None => {
                        let close_deadline = deadline.min(Instant::now() + CLOSE_TIMEOUT);
                        let _ = tokio::time::timeout_at(
                            close_deadline,
                            socket.send(Message::Text(
                                serde_json::json!(["NEG-CLOSE", sub_id]).to_string(),
                            )),
                        )
                        .await;
                        let ids = need_ids
                            .into_iter()
                            .map(|id| hex::encode(id.as_bytes()))
                            .collect();
                        return Ok(NegOutcome::Reconciled(ids));
                    }
                }
            }
            Some("NEG-ERR" | "CLOSED")
                if parts.get(1).and_then(|v| v.as_str()) == Some(sub_id) =>
            {
                return Ok(NegOutcome::Unsupported);
            }
            Some("NOTICE") => {
                let notice = parts
                    .get(1)
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                if notice.contains("neg")
                    || notice.contains("unsupported")
                    || notice.contains("unknown")
                    || notice.contains("invalid")
                {
                    return Ok(NegOutcome::Unsupported);
                }
            }
            _ => {}
        }
    }
}

/// Fetch events for one author directly with a bounded 1-RTT `REQ`.
#[allow(clippy::too_many_arguments)]
pub(super) async fn query_author_req(
    socket: &mut OutboxSocket,
    sub_id: &str,
    author: &str,
    kinds: &[u16],
    since: u64,
    until: u64,
    limit: usize,
    max_bytes: usize,
    deadline: Instant,
) -> Result<Vec<StoredNostrEvent>> {
    let mut filter = serde_json::json!({
        "authors": [author],
        "since": since,
        "until": until,
        "limit": limit,
    });
    if !kinds.is_empty() {
        filter["kinds"] = serde_json::json!(kinds);
    }
    run_verified_req(
        socket, sub_id, filter, author, kinds, since, until, limit, max_bytes, deadline,
    )
    .await
}

/// Fetch a specific set of missing event IDs (from NIP-77) in bounded chunks,
/// verifying every returned event's signature and filter match.
#[allow(clippy::too_many_arguments)]
pub(super) async fn query_author_ids(
    socket: &mut OutboxSocket,
    sub_prefix: &str,
    author: &str,
    kinds: &[u16],
    since: u64,
    until: u64,
    ids: &[String],
    max_bytes: usize,
    deadline: Instant,
) -> Result<Vec<StoredNostrEvent>> {
    let mut by_id = BTreeMap::new();
    let mut remaining_bytes = max_bytes;
    for (idx, chunk) in ids.chunks(ID_FETCH_CHUNK_SIZE).enumerate() {
        let sub_id = format!("{sub_prefix}-id-{idx}");
        let filter = serde_json::json!({
            "ids": chunk,
            "limit": chunk.len(),
        });
        let events = run_verified_req(
            socket,
            &sub_id,
            filter,
            author,
            kinds,
            since,
            until,
            chunk.len(),
            remaining_bytes,
            deadline,
        )
        .await?;
        for event in events {
            let encoded_len = serde_json::to_vec(&event)?.len();
            if encoded_len > remaining_bytes {
                break;
            }
            remaining_bytes -= encoded_len;
            by_id.insert(event.id.clone(), event);
        }
    }
    Ok(by_id.into_values().collect())
}

#[allow(clippy::too_many_arguments)]
async fn run_verified_req(
    socket: &mut OutboxSocket,
    sub_id: &str,
    filter: serde_json::Value,
    author: &str,
    kinds: &[u16],
    since: u64,
    until: u64,
    limit: usize,
    max_bytes: usize,
    deadline: Instant,
) -> Result<Vec<StoredNostrEvent>> {
    let req_frame = serde_json::json!(["REQ", sub_id, filter]).to_string();
    tokio::time::timeout_at(deadline, socket.send(Message::Text(req_frame)))
        .await
        .map_err(|_| anyhow!("send REQ timed out"))?
        .context("send REQ failed")?;

    let mut events = BTreeMap::new();
    let mut total_bytes = 0usize;
    let mut messages = 0usize;
    let max_messages = limit.saturating_mul(4).saturating_add(100);

    loop {
        let msg = tokio::time::timeout_at(deadline, socket.next())
            .await
            .map_err(|_| anyhow!("timeout before EOSE"))?
            .ok_or_else(|| anyhow!("socket ended before EOSE"))?
            .context("socket error before EOSE")?;
        messages += 1;
        ensure!(messages <= max_messages, "outbox message budget exhausted");
        let raw = match msg {
            Message::Text(text) => text,
            Message::Ping(payload) => {
                let _ =
                    tokio::time::timeout_at(deadline, socket.send(Message::Pong(payload))).await;
                continue;
            }
            Message::Pong(_) => continue,
            Message::Close(_) => bail!("socket closed before EOSE"),
            _ => bail!("unexpected non-text message from outbox relay"),
        };
        total_bytes = total_bytes.saturating_add(raw.len());
        ensure!(
            total_bytes <= max_bytes.saturating_add(4096),
            "outbox byte budget exhausted"
        );
        let value: serde_json::Value =
            serde_json::from_str(&raw).context("invalid outbox relay JSON")?;
        let Some(parts) = value.as_array() else {
            continue;
        };
        if parts.get(1).and_then(|v| v.as_str()) != Some(sub_id) {
            continue;
        }
        match parts.first().and_then(|v| v.as_str()) {
            Some("EVENT") => {
                let Some(raw_event) = parts.get(2) else {
                    continue;
                };
                if serde_json::to_vec(raw_event)?.len() > MAX_EVENT_BYTES {
                    continue;
                }
                let Ok(event) = serde_json::from_value::<nostr::Event>(raw_event.clone()) else {
                    continue;
                };
                if event.verify().is_err() {
                    continue;
                }
                if event.pubkey.to_hex() != author
                    || event.created_at.as_secs() < since
                    || event.created_at.as_secs() > until
                    || (!kinds.is_empty() && !kinds.contains(&event.kind.as_u16()))
                {
                    continue;
                }
                let stored = stored_event_from_nostr_sdk_event(&event);
                if kinds.is_empty() && !hashtree_nostr::catchup::is_durable_public_event(&stored) {
                    continue;
                }
                events.insert(event.id, stored);
                if events.len() >= limit {
                    // Bounded supplemental fetch: stop once limit is reached.
                    break;
                }
            }
            Some("EOSE") => break,
            Some("CLOSED") => {
                let reason = parts
                    .get(2)
                    .and_then(|v| v.as_str())
                    .unwrap_or("closed");
                bail!("outbox relay CLOSED subscription: {reason}");
            }
            _ => {}
        }
    }

    let close_deadline = deadline.min(Instant::now() + CLOSE_TIMEOUT);
    let _ = tokio::time::timeout_at(
        close_deadline,
        socket.send(Message::Text(
            serde_json::json!(["CLOSE", sub_id]).to_string(),
        )),
    )
    .await;

    Ok(events.into_values().collect())
}
