use std::collections::BTreeMap;
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use hashtree_nostr::catchup::{CatchupError, CatchupQuery, CatchupSource, Result};
use hashtree_nostr::{stored_event_from_nostr_sdk_event, StoredNostrEvent};
use tokio::net::TcpStream;
use tokio::time::Instant;
use tokio_tungstenite::{
    connect_async_with_config,
    tungstenite::{
        error::ProtocolError,
        protocol::{frame::coding::CloseCode, WebSocketConfig},
        Error as WebSocketError, Message,
    },
    MaybeTlsStream, WebSocketStream,
};

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;
mod capacity;
mod count;
const MAX_EVENT_BYTES: usize = 1024 * 1024;
const RECONNECT_DELAY: Duration = Duration::from_millis(250);
const GATEWAY_RECONNECT_DELAY: Duration = Duration::from_secs(1);
const CLOSE_TIMEOUT: Duration = Duration::from_millis(100);

#[derive(Debug)]
struct QueryFailure {
    error: CatchupError,
    reconnect: bool,
    gateway_retry_after: Option<Duration>,
}

impl From<CatchupError> for QueryFailure {
    fn from(error: CatchupError) -> Self {
        Self {
            error,
            reconnect: false,
            gateway_retry_after: None,
        }
    }
}

impl QueryFailure {
    fn transport(context: &str, error: WebSocketError) -> Self {
        if let WebSocketError::Http(response) = &error {
            let status = response.status().as_u16();
            let delay = if matches!(status, 502 | 503 | 504) {
                match response.headers().get("retry-after") {
                    None => Some(GATEWAY_RECONNECT_DELAY),
                    Some(value) => value.to_str().ok().and_then(|value| {
                        let value = value.trim();
                        // HTTP dates and malformed values remain terminal. Never
                        // reconnect early when the requested delay is unknown.
                        if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
                            return None;
                        }
                        value.parse::<u64>().ok().map(|seconds| {
                            Duration::from_secs(seconds).max(GATEWAY_RECONNECT_DELAY)
                        })
                    }),
                }
            } else {
                None
            };
            return Self {
                // Do not include gateway bodies or arbitrary response headers.
                error: CatchupError(format!("{context}: HTTP status {status}")),
                reconnect: delay.is_some(),
                gateway_retry_after: delay,
            };
        }
        let reconnect = match &error {
            WebSocketError::ConnectionClosed
            | WebSocketError::AlreadyClosed
            | WebSocketError::Protocol(ProtocolError::ResetWithoutClosingHandshake) => true,
            WebSocketError::Io(error) => matches!(
                error.kind(),
                std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::ConnectionAborted
                    | std::io::ErrorKind::BrokenPipe
                    | std::io::ErrorKind::UnexpectedEof
            ),
            _ => false,
        };
        Self {
            error: CatchupError(format!("{context}: {error}")),
            reconnect,
            gateway_retry_after: None,
        }
    }
}

#[derive(Default)]
struct QueryBudget {
    bytes: usize,
    messages: usize,
}

#[derive(Debug)]
struct CompletedPage {
    events: Vec<StoredNostrEvent>,
    subscription: String,
}

fn note_skipped_event(counter: &mut u64, relay: &str, reason: &str) {
    *counter = counter.saturating_add(1);
    if *counter <= 5 || *counter % 1000 == 0 {
        tracing::warn!(
            relay,
            skipped = *counter,
            reason,
            "Skipped malformed or non-matching relay catch-up event"
        );
    }
}

pub(super) struct RelaySource {
    sockets: BTreeMap<String, Socket>,
    sequence: u64,
    timeout: Duration,
    max_bytes: usize,
    capacities: BTreeMap<capacity::Key, usize>,
    skip_malformed_events: bool,
    skipped_malformed_events: u64,
}

impl RelaySource {
    pub(super) fn new(timeout_secs: u64, max_bytes: usize) -> Self {
        Self {
            sockets: BTreeMap::new(),
            sequence: 0,
            timeout: Duration::from_secs(timeout_secs),
            max_bytes,
            capacities: BTreeMap::new(),
            skip_malformed_events: false,
            skipped_malformed_events: 0,
        }
    }

    /// Skip individual malformed, oversized, unverified, or out-of-filter
    /// events instead of failing the subscription and quarantining the relay.
    pub(super) fn with_skip_malformed_events(mut self, skip: bool) -> Self {
        self.skip_malformed_events = skip;
        self
    }

    async fn ensure_connected(&mut self, relay: &str) -> std::result::Result<(), QueryFailure> {
        if !self.sockets.contains_key(relay) {
            let config = WebSocketConfig {
                max_message_size: Some(MAX_EVENT_BYTES + 4096),
                max_frame_size: Some(MAX_EVENT_BYTES + 4096),
                ..Default::default()
            };
            let (socket, _) = connect_async_with_config(relay, Some(config), false)
                .await
                .map_err(|err| QueryFailure::transport("connect", err))?;
            self.sockets.insert(relay.to_owned(), socket);
        }
        Ok(())
    }

    #[cfg(test)]
    async fn query_inner(
        &mut self,
        relay: &str,
        query: &CatchupQuery,
        budget: &mut QueryBudget,
        filter_author: bool,
    ) -> std::result::Result<CompletedPage, QueryFailure> {
        let single_author = [query.author.clone()];
        let authors = filter_author.then_some(single_author.as_slice());
        self.query_inner_with_authors(
            relay,
            &query.kinds,
            query.since,
            query.until,
            query.limit,
            authors,
            budget,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn query_inner_with_authors(
        &mut self,
        relay: &str,
        kinds: &[u16],
        since: u64,
        until: u64,
        limit: usize,
        authors: Option<&[String]>,
        budget: &mut QueryBudget,
    ) -> std::result::Result<CompletedPage, QueryFailure> {
        self.ensure_connected(relay).await?;
        self.sequence += 1;
        let subscription = format!("catchup-{}", self.sequence);
        let skip_malformed = self.skip_malformed_events;
        let skipped_counter = &mut self.skipped_malformed_events;
        let socket = self.sockets.get_mut(relay).expect("connected source");
        let mut filter = serde_json::json!({
            "since": since,
            "until": until, "limit": limit,
        });
        if !kinds.is_empty() {
            filter["kinds"] = serde_json::json!(kinds);
        }
        if let Some(authors) = authors {
            filter["authors"] = serde_json::json!(authors);
        }
        let author_set: Option<std::collections::HashSet<&str>> = authors
            .filter(|list| list.len() > 1)
            .map(|list| list.iter().map(String::as_str).collect());
        socket
            .send(Message::Text(
                serde_json::json!(["REQ", subscription, filter]).to_string(),
            ))
            .await
            .map_err(|err| QueryFailure::transport("send REQ", err))?;
        let mut events = BTreeMap::new();
        loop {
            let message = socket
                .next()
                .await
                .ok_or_else(|| QueryFailure {
                    error: CatchupError("socket ended before EOSE".into()),
                    reconnect: true,
                    gateway_retry_after: None,
                })?
                .map_err(|err| QueryFailure::transport("socket before EOSE", err))?;
            budget.messages += 1;
            if budget.messages > limit.saturating_mul(4).saturating_add(100) {
                return Err(
                    CatchupError("source message budget exhausted before EOSE".into()).into(),
                );
            }
            let raw = match message {
                Message::Text(text) => text,
                Message::Ping(payload) => {
                    socket
                        .send(Message::Pong(payload))
                        .await
                        .map_err(|err| QueryFailure::transport("send PONG", err))?;
                    continue;
                }
                Message::Pong(_) => continue,
                Message::Close(frame) => {
                    return Err(QueryFailure {
                        error: CatchupError("socket closed before EOSE".into()),
                        reconnect: frame.as_ref().is_none_or(|frame| {
                            matches!(frame.code, CloseCode::Normal | CloseCode::Away)
                        }),
                        gateway_retry_after: None,
                    })
                }
                _ => return Err(CatchupError("unexpected non-text relay message".into()).into()),
            };
            budget.bytes = budget.bytes.saturating_add(raw.len());
            if budget.bytes > self.max_bytes.saturating_add(4096) {
                return Err(CatchupError("source byte budget exhausted before EOSE".into()).into());
            }
            let value: serde_json::Value = serde_json::from_str(&raw)
                .map_err(|err| CatchupError(format!("invalid relay JSON: {err}")))?;
            let parts = value
                .as_array()
                .ok_or_else(|| CatchupError("relay message must be an array".into()))?;
            if parts.get(1).and_then(|part| part.as_str()) != Some(subscription.as_str()) {
                continue;
            }
            match parts.first().and_then(|part| part.as_str()) {
                Some("EVENT") => {
                    let Some(raw_event) = parts.get(2) else {
                        if skip_malformed {
                            note_skipped_event(skipped_counter, relay, "EVENT missing payload");
                            continue;
                        }
                        return Err(CatchupError("EVENT missing payload".into()).into());
                    };
                    if serde_json::to_vec(raw_event)
                        .map_err(|err| CatchupError(err.to_string()))?
                        .len()
                        > MAX_EVENT_BYTES
                    {
                        if skip_malformed {
                            note_skipped_event(skipped_counter, relay, "event exceeds 1 MiB");
                            continue;
                        }
                        return Err(CatchupError("event exceeds 1 MiB".into()).into());
                    }
                    let event: nostr::Event = match serde_json::from_value(raw_event.clone()) {
                        Ok(event) => event,
                        Err(err) => {
                            if skip_malformed {
                                note_skipped_event(
                                    skipped_counter,
                                    relay,
                                    &format!("invalid event: {err}"),
                                );
                                continue;
                            }
                            return Err(CatchupError(format!("invalid event: {err}")).into());
                        }
                    };
                    if let Err(err) = event.verify() {
                        if skip_malformed {
                            note_skipped_event(
                                skipped_counter,
                                relay,
                                &format!("event verification: {err}"),
                            );
                            continue;
                        }
                        return Err(CatchupError(format!("event verification: {err}")).into());
                    }
                    let author_matches = match (authors, &author_set) {
                        (None, _) => true,
                        (_, Some(set)) => set.contains(event.pubkey.to_hex().as_str()),
                        (Some(list), None) => list.len() == 1 && event.pubkey.to_hex() == list[0],
                    };
                    if !author_matches
                        || event.created_at.as_secs() < since
                        || event.created_at.as_secs() > until
                        || (!kinds.is_empty() && !kinds.contains(&event.kind.as_u16()))
                    {
                        if skip_malformed {
                            note_skipped_event(
                                skipped_counter,
                                relay,
                                "signed event does not match requested filter",
                            );
                            continue;
                        }
                        return Err(CatchupError(
                            "signed event does not match requested filter".into(),
                        )
                        .into());
                    }
                    if events.len() >= limit && !events.contains_key(&event.id) {
                        if skip_malformed {
                            continue;
                        }
                        return Err(
                            CatchupError("source exceeded requested event limit".into()).into()
                        );
                    }
                    events.insert(event.id, stored_event_from_nostr_sdk_event(&event));
                }
                Some("EOSE") if parts.len() == 2 => {
                    return Ok(CompletedPage {
                        events: events.into_values().collect(),
                        subscription,
                    });
                }
                Some("CLOSED") => {
                    return Err(CatchupError("relay CLOSED subscription before EOSE".into()).into())
                }
                _ => return Err(CatchupError("unexpected subscription message".into()).into()),
            }
        }
    }

    async fn finish_page(
        &mut self,
        relay: &str,
        page: CompletedPage,
        deadline: Instant,
    ) -> Vec<StoredNostrEvent> {
        let close_deadline = deadline.min(Instant::now() + CLOSE_TIMEOUT);
        let closed = if let Some(socket) = self.sockets.get_mut(relay) {
            matches!(
                tokio::time::timeout_at(
                    close_deadline,
                    socket.send(Message::Text(
                        serde_json::json!(["CLOSE", page.subscription]).to_string()
                    ))
                )
                .await,
                Ok(Ok(()))
            )
        } else {
            false
        };
        if !closed {
            self.sockets.remove(relay);
        }
        // EOSE already established completion. Cleanup failure cannot discard
        // verified results, and an unhealthy connection is never reused.
        page.events
    }
}

impl RelaySource {
    async fn query_page_with_authors(
        &mut self,
        relay: &str,
        kinds: &[u16],
        since: u64,
        until: u64,
        limit: usize,
        authors: Option<&[String]>,
    ) -> Result<Vec<StoredNostrEvent>> {
        let deadline = Instant::now() + self.timeout;
        let mut budget = QueryBudget::default();
        let result = tokio::time::timeout_at(deadline, async {
            for attempt in 0..=1 {
                match self
                    .query_inner_with_authors(
                        relay,
                        kinds,
                        since,
                        until,
                        limit,
                        authors,
                        &mut budget,
                    )
                    .await
                {
                    Ok(page) => return Ok(page),
                    Err(failure) => {
                        self.sockets.remove(relay);
                        if attempt == 1 || !failure.reconnect {
                            return Err(failure.error);
                        }
                        if failure.gateway_retry_after.is_some_and(|delay| {
                            delay >= deadline.saturating_duration_since(Instant::now())
                        }) {
                            return Err(failure.error);
                        }
                        tokio::time::sleep(failure.gateway_retry_after.unwrap_or(RECONNECT_DELAY))
                            .await;
                    }
                }
            }
            unreachable!("bounded reconnect loop always returns")
        })
        .await
        .unwrap_or_else(|_| {
            Err(CatchupError(
                "timeout before EOSE; coverage incomplete".into(),
            ))
        });
        match result {
            Ok(page) => Ok(self.finish_page(relay, page, deadline).await),
            Err(error) => {
                self.sockets.remove(relay);
                Err(error)
            }
        }
    }

    async fn query_page(
        &mut self,
        relay: &str,
        query: &CatchupQuery,
        filter_author: bool,
    ) -> Result<Vec<StoredNostrEvent>> {
        let single_author = [query.author.clone()];
        let authors = filter_author.then_some(single_author.as_slice());
        self.query_page_with_authors(
            relay,
            &query.kinds,
            query.since,
            query.until,
            query.limit,
            authors,
        )
        .await
    }

    pub(super) async fn query_authors_page(
        &mut self,
        relay: &str,
        authors: &[String],
        kinds: &[u16],
        since: u64,
        until: u64,
        limit: usize,
    ) -> Result<Vec<StoredNostrEvent>> {
        self.query_page_with_authors(relay, kinds, since, until, limit, Some(authors))
            .await
    }
}

impl CatchupSource for RelaySource {
    async fn exact_count(&mut self, relay: &str, query: &CatchupQuery) -> Result<Option<usize>> {
        self.count(relay, query).await
    }
    async fn observed_capacity(&mut self, relay: &str, query: &CatchupQuery) -> Result<usize> {
        self.capacity(relay, query).await
    }
    async fn query(&mut self, relay: &str, query: &CatchupQuery) -> Result<Vec<StoredNostrEvent>> {
        self.query_page(relay, query, true).await
    }
}

#[cfg(test)]
mod tests;
