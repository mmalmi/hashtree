//! BUD-03 (kind 10063) author Blossom server list discovery and sanitization.

use super::*;
use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// BUD-03 User Server List replaceable event kind.
pub const BLOSSOM_SERVER_LIST_KIND: u16 = 10063;
/// Maximum number of sanitized read-only Blossom servers accepted per author.
pub const MAX_AUTHOR_BLOSSOM_SERVERS: usize = 6;

const AUTHOR_BLOSSOM_SETTLE_AFTER_EVENT: Duration = Duration::from_millis(350);

fn is_private_or_reserved_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    a == 0
        || a == 10
        || a == 127
        || (a == 100 && (64..=127).contains(&b))
        || (a == 169 && b == 254)
        || (a == 172 && (16..=31).contains(&b))
        || (a == 192 && b == 0 && (c == 0 || c == 2))
        || (a == 192 && b == 168)
        || (a == 198 && (b == 18 || b == 19))
        || (a == 198 && b == 51 && c == 100)
        || (a == 203 && b == 0 && c == 113)
        || a >= 224
}

fn is_public_global_unicast_ipv6(ip: Ipv6Addr) -> bool {
    let [s0, s1, ..] = ip.segments();
    // Global unicast range is 2000::/3 (0x2000..=0x3fff), excluding RFC 3849 2001:db8::/32.
    (0x2000..=0x3fff).contains(&s0) && !(s0 == 0x2001 && s1 == 0x0db8)
}

fn unbracket_host(raw: &str) -> &str {
    raw.strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(raw)
}

fn is_allowed_test_loopback_host(raw_host: &str) -> bool {
    let host = unbracket_host(raw_host).trim_end_matches('.');
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

fn is_allowed_public_host(raw_host: &str) -> bool {
    let unbracketed = unbracket_host(raw_host);
    if let Ok(ip) = unbracketed.parse::<IpAddr>() {
        return match ip {
            IpAddr::V4(v4) => !is_private_or_reserved_ipv4(v4),
            IpAddr::V6(v6) => is_public_global_unicast_ipv6(v6),
        };
    }

    let domain = unbracketed.to_ascii_lowercase();
    let domain = domain.trim_end_matches('.');
    if domain.is_empty()
        || domain == "localhost"
        || domain.ends_with(".localhost")
        || domain == "local"
        || domain.ends_with(".local")
        || domain.ends_with(".internal")
        || domain.ends_with(".home.arpa")
    {
        return false;
    }
    // Require a multi-label DNS hostname (reject bare intranet hostnames).
    domain.contains('.') && !domain.starts_with('.') && !domain.contains("..")
}

/// Sanitize an untrusted BUD-03 Blossom server URL advertised by an author.
///
/// Production (`allow_loopback_http = false`) allows only public `https://` servers
/// without credentials, queries, or fragments. Loopback `http://` (and loopback `https://`)
/// are accepted only when `allow_loopback_http` is explicitly enabled for local tests.
pub fn sanitize_author_blossom_server_url(raw: &str, allow_loopback_http: bool) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    let parsed = Url::parse(trimmed).ok()?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return None;
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return None;
    }

    let host = parsed.host_str()?;
    match parsed.scheme() {
        "https" => {
            if !is_allowed_public_host(host)
                && !(allow_loopback_http && is_allowed_test_loopback_host(host))
            {
                return None;
            }
        }
        "http" => {
            if !(allow_loopback_http && is_allowed_test_loopback_host(host)) {
                return None;
            }
        }
        _ => return None,
    }

    Some(parsed.as_str().trim_end_matches('/').to_string())
}

/// Build a Nostr filter for an author's BUD-03 kind 10063 Blossom server list.
pub fn blossom_server_list_filter(author: PublicKey) -> Filter {
    Filter::new()
        .author(author)
        .kind(Kind::Custom(BLOSSOM_SERVER_LIST_KIND))
        .limit(10)
}

fn parse_author_blossom_server_list_event_with_limit(
    event: &Event,
    expected_pubkey: Option<&PublicKey>,
    allow_loopback_http: bool,
    max_servers: Option<usize>,
) -> Option<Vec<String>> {
    if event.kind != Kind::Custom(BLOSSOM_SERVER_LIST_KIND) {
        return None;
    }
    if let Some(expected) = expected_pubkey {
        if &event.pubkey != expected {
            return None;
        }
    }

    let mut servers = Vec::new();
    let mut seen = HashSet::new();
    for tag in event.tags.iter() {
        let slice = tag.as_slice();
        if slice.len() < 2 || slice[0].as_str() != "server" {
            continue;
        }
        if let Some(url) = sanitize_author_blossom_server_url(&slice[1], allow_loopback_http) {
            if seen.insert(url.clone()) {
                servers.push(url);
                if max_servers.is_some_and(|limit| servers.len() >= limit) {
                    break;
                }
            }
        }
    }

    Some(servers)
}

/// Parse sanitized Blossom read server URLs from a BUD-03 kind 10063 event.
///
/// Returns `None` if the event is not a matching kind 10063 event (or pubkey mismatch);
/// returns `Some(vec![])` if valid with no usable servers.
pub fn parse_author_blossom_server_list_event(
    event: &Event,
    expected_pubkey: Option<&PublicKey>,
    allow_loopback_http: bool,
) -> Option<Vec<String>> {
    parse_author_blossom_server_list_event_with_limit(
        event,
        expected_pubkey,
        allow_loopback_http,
        Some(MAX_AUTHOR_BLOSSOM_SERVERS),
    )
}

/// Select the newest verified NIP-01 replaceable BUD-03 event for `expected_pubkey`
/// and return its sanitized read-only Blossom server URLs.
pub fn select_latest_author_blossom_servers<'a, I>(
    events: I,
    expected_pubkey: &PublicKey,
    allow_loopback_http: bool,
) -> Vec<String>
where
    I: IntoIterator<Item = &'a Event>,
{
    let mut latest: Option<(&Event, Vec<String>)> = None;
    for event in events {
        if event.kind != Kind::Custom(BLOSSOM_SERVER_LIST_KIND) || &event.pubkey != expected_pubkey
        {
            continue;
        }
        if let Some((current, _)) = latest {
            if !is_newer_event(event, current.created_at, Some(current.id)) {
                continue;
            }
        }
        if event.verify().is_err() {
            continue;
        }
        if let Some(urls) = parse_author_blossom_server_list_event(
            event,
            Some(expected_pubkey),
            allow_loopback_http,
        ) {
            latest = Some((event, urls));
        }
    }

    latest.map(|(_, urls)| urls).unwrap_or_default()
}

/// Append author read-only Blossom servers after the viewer's configured read servers,
/// preserving configured server order and deduplicating normalized URLs.
pub fn merge_read_blossom_servers(
    configured: &[String],
    author_read_servers: &[String],
) -> Vec<String> {
    let mut merged = Vec::with_capacity(configured.len() + author_read_servers.len());
    let mut seen = HashSet::with_capacity(configured.len() + author_read_servers.len());

    for server in configured {
        let normalized = server.trim().trim_end_matches('/');
        if normalized.is_empty() {
            continue;
        }
        if seen.insert(normalized.to_string()) {
            merged.push(server.clone());
        }
    }

    for server in author_read_servers {
        let normalized = server.trim().trim_end_matches('/');
        if normalized.is_empty() {
            continue;
        }
        if seen.insert(normalized.to_string()) {
            merged.push(normalized.to_string());
        }
    }

    merged
}

/// Merge locally configured write servers with the signer's own BUD-03 (kind 10063)
/// Blossom servers, preserving configured server order and deduplicating normalized URLs.
pub fn merge_write_blossom_servers(configured: &[String], own_servers: &[String]) -> Vec<String> {
    merge_read_blossom_servers(configured, own_servers)
}

fn parse_author_pubkey(author_or_key: &str) -> Result<PublicKey, ResolverError> {
    let author = author_or_key
        .split('/')
        .next()
        .unwrap_or(author_or_key)
        .trim();
    if author.is_empty() {
        return Err(ResolverError::InvalidKey("Empty author pubkey".into()));
    }
    PublicKey::parse(author)
        .map_err(|e| ResolverError::InvalidKey(format!("Invalid author pubkey: {e}")))
}

/// Result of publishing a BUD-03 kind 10063 Blossom server list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishedBlossomServerList {
    pub event_id: EventId,
    pub servers: Vec<String>,
    pub published: bool,
    pub merged_existing_count: usize,
}

/// Merge Blossom servers for publishing a BUD-03 kind 10063 replaceable event.
///
/// Every URL is sanitized (public `https://` only unless `allow_loopback_http` is set).
/// When `replace` is false (default), existing valid servers are preserved first and new
/// servers are appended without duplicates so servers configured in other Nostr apps are
/// never clobbered.
pub fn merge_blossom_server_list_for_publish(
    existing: &[String],
    additions: &[String],
    replace: bool,
    allow_loopback_http: bool,
) -> Vec<String> {
    let mut merged = Vec::new();
    let mut seen = HashSet::new();

    if !replace {
        for raw in existing {
            if let Some(url) = sanitize_author_blossom_server_url(raw, allow_loopback_http) {
                if seen.insert(url.clone()) {
                    merged.push(url);
                }
            }
        }
    }

    for raw in additions {
        if let Some(url) = sanitize_author_blossom_server_url(raw, allow_loopback_http) {
            if seen.insert(url.clone()) {
                merged.push(url);
            }
        }
    }

    merged
}

/// Build a BUD-03 kind 10063 EventBuilder with normalized `server` tags and a strictly
/// monotonic timestamp relative to any known prior replaceable event.
pub fn blossom_server_list_event_builder(
    servers: &[String],
    latest_existing_created_at: Option<Timestamp>,
) -> EventBuilder {
    let mut tags = Vec::with_capacity(servers.len() + 1);
    tags.push(Tag::custom(
        TagKind::Custom("alt".into()),
        ["File servers used by the user"],
    ));
    for server in servers {
        tags.push(Tag::custom(
            TagKind::Custom("server".into()),
            [server.as_str()],
        ));
    }

    EventBuilder::new(Kind::Custom(BLOSSOM_SERVER_LIST_KIND), "")
        .tags(tags)
        .custom_created_at(next_replaceable_created_at(
            Timestamp::now(),
            latest_existing_created_at,
        ))
}

impl NostrRootResolver {
    async fn observe_author_blossom_list_with_options(
        &self,
        author: &str,
        timeout: Duration,
        allow_loopback_http: bool,
        max_servers: Option<usize>,
        finish_on_all_eose: bool,
    ) -> Result<(Vec<String>, Option<(Timestamp, String)>), ResolverError> {
        let pubkey = parse_author_pubkey(author)?;
        if self.config.relays.is_empty() {
            return Ok((Vec::new(), None));
        }

        let filter = blossom_server_list_filter(pubkey);
        let id = SubscriptionId::generate();
        let expected_relays = self.config.relays.len();
        let mut notifications = self.client.notifications();
        let mut latest: Option<(VerifiedEvent, Vec<String>)> = None;
        let mut seen_ids: HashSet<EventId> = HashSet::new();
        let mut eose_relays: HashSet<RelayUrl> = HashSet::new();

        let started = tokio::time::Instant::now();
        let hard_deadline = started + timeout;
        let mut settle_deadline: Option<tokio::time::Instant> = None;

        self.client
            .subscribe_with_id(id.clone(), filter, None)
            .await
            .map_err(|error| ResolverError::Network(error.to_string()))?;

        loop {
            let effective_deadline = settle_deadline
                .map(|settle| settle.min(hard_deadline))
                .unwrap_or(hard_deadline);
            let now = tokio::time::Instant::now();
            if now >= effective_deadline {
                break;
            }
            let remaining = effective_deadline - now;
            let recv = tokio::time::timeout(remaining, notifications.recv()).await;
            let Ok(Ok(notification)) = recv else {
                break;
            };

            let RelayPoolNotification::Message { relay_url, message } = notification else {
                continue;
            };

            match message {
                RelayMessage::Event {
                    subscription_id,
                    event,
                } if subscription_id.as_ref() == &id => {
                    let raw_event = event.into_owned();
                    if !seen_ids.insert(raw_event.id)
                        || raw_event.kind != Kind::Custom(BLOSSOM_SERVER_LIST_KIND)
                        || raw_event.pubkey != pubkey
                    {
                        continue;
                    }
                    if latest.as_ref().is_some_and(|(current, _)| {
                        !is_newer_event(&raw_event, current.created_at(), Some(current.id()))
                    }) {
                        continue;
                    }
                    let Ok(verified) = VerifiedEvent::try_from(raw_event) else {
                        continue;
                    };
                    if let Some(urls) = parse_author_blossom_server_list_event_with_limit(
                        verified.as_event(),
                        Some(&pubkey),
                        allow_loopback_http,
                        max_servers,
                    ) {
                        latest = Some((verified, urls));
                        if eose_relays.len() >= expected_relays {
                            break;
                        }
                        settle_deadline.get_or_insert_with(|| {
                            tokio::time::Instant::now() + AUTHOR_BLOSSOM_SETTLE_AFTER_EVENT
                        });
                    }
                }
                RelayMessage::EndOfStoredEvents(subscription_id)
                | RelayMessage::Closed {
                    subscription_id, ..
                } if subscription_id.as_ref() == &id => {
                    eose_relays.insert(relay_url);
                    // Only break immediately once a signed kind 10063 event has been observed
                    // and every configured relay reported EOSE. When no event has been seen yet
                    // and `finish_on_all_eose` is enabled, start a short settle grace once a
                    // quorum of relays reports EOSE so any event arriving alongside EOSE is not
                    // dropped while still avoiding waiting the full timeout on empty/slow relays.
                    if latest.is_some() && eose_relays.len() >= expected_relays {
                        break;
                    }
                    if finish_on_all_eose && eose_relays.len() >= expected_relays.min(2) {
                        settle_deadline.get_or_insert_with(|| {
                            tokio::time::Instant::now() + AUTHOR_BLOSSOM_SETTLE_AFTER_EVENT
                        });
                    }
                }
                _ => {}
            }
        }

        self.client.unsubscribe(&id).await;
        Ok(match latest {
            Some((verified, urls)) => (
                urls,
                Some((verified.created_at(), verified.id().to_hex())),
            ),
            None => (Vec::new(), None),
        })
    }

    /// Resolve an author's BUD-03 kind 10063 read-only Blossom servers from connected relays.
    /// Accepts an `npub`, hex pubkey, or `npub/tree` resolver key.
    pub async fn resolve_author_blossom_servers(
        &self,
        author: &str,
        timeout: Duration,
    ) -> Result<Vec<String>, ResolverError> {
        self.resolve_author_blossom_servers_with_options(author, timeout, false)
            .await
    }

    /// Resolve an author's BUD-03 kind 10063 read-only Blossom servers with explicit loopback control.
    pub async fn resolve_author_blossom_servers_with_options(
        &self,
        author: &str,
        timeout: Duration,
        allow_loopback_http: bool,
    ) -> Result<Vec<String>, ResolverError> {
        let (urls, _) = self
            .observe_author_blossom_list_with_options(
                author,
                timeout,
                allow_loopback_http,
                Some(MAX_AUTHOR_BLOSSOM_SERVERS),
                false,
            )
            .await?;
        Ok(urls)
    }

    /// Resolve the local signer's own BUD-03 kind 10063 Blossom write servers from connected relays.
    /// Finishes promptly once a quorum of relays replies EOSE so pushes without a published kind 10063
    /// do not block for the full timeout.
    pub async fn resolve_own_blossom_servers(
        &self,
        author: &str,
        timeout: Duration,
    ) -> Result<Vec<String>, ResolverError> {
        self.resolve_own_blossom_servers_with_options(author, timeout, false)
            .await
    }

    /// Resolve the local signer's own BUD-03 kind 10063 Blossom write servers with explicit loopback control.
    pub async fn resolve_own_blossom_servers_with_options(
        &self,
        author: &str,
        timeout: Duration,
        allow_loopback_http: bool,
    ) -> Result<Vec<String>, ResolverError> {
        let (urls, _) = self
            .observe_author_blossom_list_with_options(
                author,
                timeout,
                allow_loopback_http,
                Some(MAX_AUTHOR_BLOSSOM_SERVERS),
                true,
            )
            .await?;
        Ok(urls)
    }

    /// Resolve the local signer's own BUD-03 kind 10063 snapshot `(servers, Some((created_at, event_id)))`
    /// for stale-while-revalidate caching with NIP-01 replaceable event ordering.
    pub async fn resolve_own_blossom_snapshot_with_options(
        &self,
        author: &str,
        timeout: Duration,
        allow_loopback_http: bool,
    ) -> Result<(Vec<String>, Option<(u64, String)>), ResolverError> {
        let (urls, meta) = self
            .observe_author_blossom_list_with_options(
                author,
                timeout,
                allow_loopback_http,
                Some(MAX_AUTHOR_BLOSSOM_SERVERS),
                true,
            )
            .await?;
        Ok((urls, meta.map(|(ts, id)| (ts.as_secs(), id))))
    }

    /// Observe all sanitized BUD-03 kind 10063 Blossom servers for an author without applying
    /// the untrusted read fan-out cap (useful for CLI listing and merge-safe publish previews).
    pub async fn observe_author_blossom_servers_uncapped(
        &self,
        author: &str,
        timeout: Duration,
    ) -> Result<Vec<String>, ResolverError> {
        let (urls, _) = self
            .observe_author_blossom_list_with_options(author, timeout, false, None, false)
            .await?;
        Ok(urls)
    }

    /// Publish a BUD-03 kind 10063 Blossom server list for the configured signing key.
    ///
    /// By default (`replace = false`), existing published servers are fetched first and
    /// preserved so servers configured in other Nostr clients are not overwritten.
    pub async fn publish_blossom_servers(
        &self,
        servers: &[String],
        replace: bool,
        observe_existing_timeout: Duration,
    ) -> Result<PublishedBlossomServerList, ResolverError> {
        self.publish_blossom_servers_with_options(servers, replace, observe_existing_timeout, false)
            .await
    }

    /// Publish a BUD-03 kind 10063 Blossom server list with explicit loopback control (for tests).
    pub async fn publish_blossom_servers_with_options(
        &self,
        servers: &[String],
        replace: bool,
        observe_existing_timeout: Duration,
        allow_loopback_http: bool,
    ) -> Result<PublishedBlossomServerList, ResolverError> {
        let keys = self
            .config
            .secret_key
            .as_ref()
            .ok_or(ResolverError::NotAuthorized)?;
        let pubkey_hex = keys.public_key().to_hex();

        let (existing_urls, latest_meta) = self
            .observe_author_blossom_list_with_options(
                &pubkey_hex,
                observe_existing_timeout,
                allow_loopback_http,
                None,
                false,
            )
            .await?;
        let latest_created_at = latest_meta.map(|(ts, _)| ts);

        let merged = merge_blossom_server_list_for_publish(
            &existing_urls,
            servers,
            replace,
            allow_loopback_http,
        );
        if merged.is_empty() && !replace {
            return Err(ResolverError::InvalidKey(
                "No public HTTPS Blossom servers to publish".into(),
            ));
        }

        let event = blossom_server_list_event_builder(&merged, latest_created_at)
            .sign_with_keys(keys)
            .map_err(|e| ResolverError::Other(format!("Failed to sign kind 10063 event: {e}")))?;
        let event_id = event.id;

        let output =
            self.client.send_event(&event).await.map_err(|e| {
                ResolverError::Network(format!("Failed to publish kind 10063: {e}"))
            })?;

        Ok(PublishedBlossomServerList {
            event_id,
            servers: merged,
            published: !output.success.is_empty(),
            merged_existing_count: if replace { 0 } else { existing_urls.len() },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_accepts_public_https_and_normalizes() {
        assert_eq!(
            sanitize_author_blossom_server_url("https://img.sprovoost.nl/", false),
            Some("https://img.sprovoost.nl".to_string())
        );
        assert_eq!(
            sanitize_author_blossom_server_url("  HTTPS://CDN.Example.COM:8443/blossom/// ", false),
            Some("https://cdn.example.com:8443/blossom".to_string())
        );
        assert_eq!(
            sanitize_author_blossom_server_url("https://1.1.1.1/", false),
            Some("https://1.1.1.1".to_string())
        );
        assert_eq!(
            sanitize_author_blossom_server_url("https://[2606:4700:4700::1111]/", false),
            Some("https://[2606:4700:4700::1111]".to_string())
        );
    }

    #[test]
    fn sanitize_rejects_unsafe_or_non_public_urls_in_production() {
        for url in [
            "http://img.sprovoost.nl",
            "http://127.0.0.1:8080",
            "http://localhost:8080",
            "https://localhost:8443",
            "https://sub.localhost",
            "https://localhost.",
            "https://printer.local",
            "https://service.internal",
            "https://router",
            "https://127.0.0.1",
            "https://127.1",
            "https://0x7f000001",
            "https://0.0.0.0",
            "https://10.0.0.1",
            "https://100.64.0.1",
            "https://169.254.169.254",
            "https://172.16.0.1",
            "https://192.168.1.1",
            "https://224.0.0.1",
            "https://[::1]",
            "https://[::]",
            "https://[::ffff:127.0.0.1]",
            "https://[fc00::1]",
            "https://[fd12::1]",
            "https://[fe80::1]",
            "https://[2001:db8::1]",
            "https://user:pass@img.sprovoost.nl",
            "https://img.sprovoost.nl/?foo=bar",
            "https://img.sprovoost.nl/#frag",
            "javascript:alert(1)",
            "file:///etc/passwd",
            "",
        ] {
            assert_eq!(
                sanitize_author_blossom_server_url(url, false),
                None,
                "expected URL to be rejected: {url}"
            );
        }
    }

    #[test]
    fn sanitize_allows_loopback_http_only_when_opted_in() {
        assert_eq!(
            sanitize_author_blossom_server_url("http://127.0.0.1:18780/", true),
            Some("http://127.0.0.1:18780".to_string())
        );
        assert_eq!(
            sanitize_author_blossom_server_url("http://localhost:18780/", true),
            Some("http://localhost:18780".to_string())
        );
        assert_eq!(
            sanitize_author_blossom_server_url("http://img.sprovoost.nl/", true),
            None
        );
        assert_eq!(
            sanitize_author_blossom_server_url("http://192.168.1.5:8080/", true),
            None
        );
    }

    #[test]
    fn parse_and_select_latest_replaceable_event() {
        let author = Keys::generate();
        let other = Keys::generate();

        let older = EventBuilder::new(Kind::Custom(BLOSSOM_SERVER_LIST_KIND), "")
            .tags([Tag::custom(
                TagKind::Custom("server".into()),
                ["https://old.example.com/"],
            )])
            .custom_created_at(Timestamp::from(100))
            .sign_with_keys(&author)
            .unwrap();

        let newer = EventBuilder::new(Kind::Custom(BLOSSOM_SERVER_LIST_KIND), "")
            .tags([
                Tag::custom(
                    TagKind::Custom("server".into()),
                    ["https://img.sprovoost.nl/"],
                ),
                Tag::custom(
                    TagKind::Custom("server".into()),
                    ["https://img.sprovoost.nl"],
                ),
                Tag::custom(TagKind::Custom("server".into()), ["http://127.0.0.1:8080"]),
                Tag::custom(
                    TagKind::Custom("server".into()),
                    ["https://one.example.com/"],
                ),
                Tag::custom(
                    TagKind::Custom("server".into()),
                    ["https://two.example.com/"],
                ),
                Tag::custom(
                    TagKind::Custom("server".into()),
                    ["https://three.example.com/"],
                ),
                Tag::custom(
                    TagKind::Custom("server".into()),
                    ["https://four.example.com/"],
                ),
                Tag::custom(
                    TagKind::Custom("server".into()),
                    ["https://five.example.com/"],
                ),
                Tag::custom(
                    TagKind::Custom("server".into()),
                    ["https://six.example.com/"],
                ),
            ])
            .custom_created_at(Timestamp::from(200))
            .sign_with_keys(&author)
            .unwrap();

        let wrong_author = EventBuilder::new(Kind::Custom(BLOSSOM_SERVER_LIST_KIND), "")
            .tags([Tag::custom(
                TagKind::Custom("server".into()),
                ["https://evil.example.com/"],
            )])
            .custom_created_at(Timestamp::from(300))
            .sign_with_keys(&other)
            .unwrap();

        let selected = select_latest_author_blossom_servers(
            [&older, &wrong_author, &newer],
            &author.public_key(),
            false,
        );
        assert_eq!(
            selected,
            vec![
                "https://img.sprovoost.nl",
                "https://one.example.com",
                "https://two.example.com",
                "https://three.example.com",
                "https://four.example.com",
                "https://five.example.com",
            ]
        );
    }

    #[test]
    fn merge_appends_author_servers_without_reordering_or_duplicating() {
        let configured = vec![
            "https://cdn.iris.to/".to_string(),
            "https://blossom.primal.net".to_string(),
        ];
        let author = vec![
            "https://cdn.iris.to".to_string(),
            "https://img.sprovoost.nl/".to_string(),
            "https://img.sprovoost.nl".to_string(),
        ];
        assert_eq!(
            merge_read_blossom_servers(&configured, &author),
            vec![
                "https://cdn.iris.to/",
                "https://blossom.primal.net",
                "https://img.sprovoost.nl",
            ]
        );
    }

    #[test]
    fn merge_for_publish_preserves_existing_filters_private_and_supports_replace() {
        let existing = vec![
            "https://blossom.primal.net/".to_string(),
            "http://127.0.0.1:8080".to_string(),
        ];
        let additions = vec![
            "https://img.sprovoost.nl/".to_string(),
            "https://blossom.primal.net".to_string(),
            "https://192.168.1.5".to_string(),
        ];

        assert_eq!(
            merge_blossom_server_list_for_publish(&existing, &additions, false, false),
            vec!["https://blossom.primal.net", "https://img.sprovoost.nl"]
        );
        assert_eq!(
            merge_blossom_server_list_for_publish(&existing, &additions, true, false),
            vec!["https://img.sprovoost.nl", "https://blossom.primal.net"]
        );
    }

    #[test]
    fn merge_write_blossom_servers_appends_own_servers_without_duplicating() {
        let configured = vec!["https://upload.iris.to/".to_string()];
        let own = vec![
            "https://upload.iris.to".to_string(),
            "https://blossom.primal.net/".to_string(),
            "https://img.sprovoost.nl".to_string(),
            "https://img.sprovoost.nl/".to_string(),
        ];
        assert_eq!(
            merge_write_blossom_servers(&configured, &own),
            vec![
                "https://upload.iris.to/",
                "https://blossom.primal.net",
                "https://img.sprovoost.nl",
            ]
        );
    }
}
