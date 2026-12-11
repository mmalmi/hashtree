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

/// Parse sanitized Blossom read server URLs from a BUD-03 kind 10063 event.
///
/// Returns `None` if the event is not a matching kind 10063 event (or pubkey mismatch);
/// returns `Some(vec![])` if valid with no usable servers.
pub fn parse_author_blossom_server_list_event(
    event: &Event,
    expected_pubkey: Option<&PublicKey>,
    allow_loopback_http: bool,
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
                if servers.len() >= MAX_AUTHOR_BLOSSOM_SERVERS {
                    break;
                }
            }
        }
    }

    Some(servers)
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
        if event.kind != Kind::Custom(BLOSSOM_SERVER_LIST_KIND)
            || &event.pubkey != expected_pubkey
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
        if let Some(urls) =
            parse_author_blossom_server_list_event(event, Some(expected_pubkey), allow_loopback_http)
        {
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

fn parse_author_pubkey(author_or_key: &str) -> Result<PublicKey, ResolverError> {
    let author = author_or_key.split('/').next().unwrap_or(author_or_key).trim();
    if author.is_empty() {
        return Err(ResolverError::InvalidKey("Empty author pubkey".into()));
    }
    PublicKey::parse(author)
        .map_err(|e| ResolverError::InvalidKey(format!("Invalid author pubkey: {e}")))
}

impl NostrRootResolver {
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
        let pubkey = parse_author_pubkey(author)?;
        if self.config.relays.is_empty() {
            return Ok(Vec::new());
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

        let sub_result = self
            .client
            .subscribe_with_id(id.clone(), filter, None)
            .await
            .map_err(|error| ResolverError::Network(error.to_string()));
        if let Err(err) = sub_result {
            return Err(err);
        }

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
                    if let Some(urls) = parse_author_blossom_server_list_event(
                        verified.as_event(),
                        Some(&pubkey),
                        allow_loopback_http,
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
                    // EOSE alone is not proof of absence; only finish early once at least one
                    // signed kind 10063 event has been observed and all relays reported EOSE.
                    if latest.is_some() && eose_relays.len() >= expected_relays {
                        break;
                    }
                }
                _ => {}
            }
        }

        self.client.unsubscribe(&id).await;
        Ok(latest.map(|(_, urls)| urls).unwrap_or_default())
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
                Tag::custom(TagKind::Custom("server".into()), ["https://img.sprovoost.nl/"]),
                Tag::custom(TagKind::Custom("server".into()), ["https://img.sprovoost.nl"]),
                Tag::custom(TagKind::Custom("server".into()), ["http://127.0.0.1:8080"]),
                Tag::custom(TagKind::Custom("server".into()), ["https://one.example.com/"]),
                Tag::custom(TagKind::Custom("server".into()), ["https://two.example.com/"]),
                Tag::custom(TagKind::Custom("server".into()), ["https://three.example.com/"]),
                Tag::custom(TagKind::Custom("server".into()), ["https://four.example.com/"]),
                Tag::custom(TagKind::Custom("server".into()), ["https://five.example.com/"]),
                Tag::custom(TagKind::Custom("server".into()), ["https://six.example.com/"]),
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
}
