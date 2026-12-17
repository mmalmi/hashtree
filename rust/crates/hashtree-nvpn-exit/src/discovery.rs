//! Kind `37196` Nostr VPN paid exit offer discovery, kind `7368` exit rating
//! aggregation, and automatic multi-exit ranking.

use std::collections::{HashMap, HashSet};
use std::net::Ipv4Addr;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use nostr::nips::nip19::{FromBech32, ToBech32};
use nostr::{Alphabet, Event, Filter, Kind, PublicKey, SingleLetterTag};
use serde::{Deserialize, Serialize};
use url::Url;

use crate::{ExitError, Result};

/// Parameterized replaceable kind published by Nostr VPN paid exit nodes.
pub const PAID_ROUTE_OFFER_KIND: u16 = 37_196;
/// Fact-op event kind carrying exit quality ratings (`vpn.exit`).
pub const RATING_FACT_KIND: u16 = 7_368;
pub const EXIT_RATING_SCOPE: &str = "vpn.exit";

/// Default upper bound (100 sat/GB) when automatically picking paid exit offers.
pub const AUTO_EXIT_MAX_PRICE_MSAT_PER_GB: u64 = 100_000;
/// Cooldown after a transport/connect failure before retrying a seller automatically.
pub const LEG_COOLDOWN_MS: u64 = 90_000;

/// Rating freshness window (30 days) and future clock-skew tolerance (5 minutes).
const RATING_MAX_AGE_SECS: u64 = 30 * 86_400;
const FUTURE_SKEW_SECS: u64 = 300;
const OFFER_FALLBACK_TTL_SECS: u64 = 7_200;

pub const DEFAULT_EXIT_RELAYS: &[&str] = &[
    "wss://temp.iris.to",
    "wss://vault.iris.to",
    "wss://nos.lol",
    "wss://relay.damus.io",
    "wss://relay.primal.net",
    "wss://relay.ditto.pub",
];

/// Default public FIPS WebSocket bootstrap seeds.
pub const DEFAULT_FIPS_WS_SEEDS: &[&str] =
    &["wss://fips2.iris.to/fips", "wss://fips1.iris.to/fips"];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaidExitOffer {
    pub event_id: String,
    pub offer_id: String,
    /// Seller x-only 64-hex Nostr/FIPS public key (lowercase).
    pub seller_pubkey: String,
    pub seller_npub: String,
    /// Cashu Spilman 66-hex compressed secp256k1 receiver public key.
    pub receiver_pubkey: String,
    /// Protocol version (`"5"` = output_version 2).
    pub protocol_version: String,
    pub accepted_mints: Vec<String>,
    pub price_msat_per_gb: u64,
    pub max_channel_capacity_sat: u64,
    pub channel_expiry_secs: u64,
    pub free_probe_units: u64,
    pub grace_units: u64,
    pub country: Option<String>,
    pub network_class: Option<String>,
    pub asn: Option<u32>,
    pub latency_ms: Option<u64>,
    pub fips_endpoints: Vec<String>,
    pub created_at: u64,
    pub expires_at: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExitRatingSummary {
    pub subject_pubkey: String,
    /// Rounded mean rating in `[-100, 100]`.
    pub score: i64,
    pub rater_count: usize,
    pub latest_created_at: u64,
}

#[derive(Debug, Clone, Default)]
pub struct DiscoveredExitMarket {
    pub offers: Vec<PaidExitOffer>,
    pub ratings: HashMap<String, ExitRatingSummary>,
}

/// Normalize a Cashu mint URL: lowercase scheme & host, preserve path case, strip trailing `/`.
pub fn normalize_mint_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parsed = Url::parse(trimmed).ok()?;
    let scheme = parsed.scheme().to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let host = parsed.host_str()?.to_ascii_lowercase();
    let mut out = format!("{scheme}://{host}");
    if let Some(port) = parsed.port() {
        let is_default = (scheme == "https" && port == 443) || (scheme == "http" && port == 80);
        if !is_default {
            out.push(':');
            out.push_str(&port.to_string());
        }
    }
    let path = parsed.path().trim_end_matches('/');
    if !path.is_empty() {
        out.push_str(path);
    }
    Some(out)
}

/// Public mainnet Cashu mint filter: requires HTTPS and rejects testnut/localhost/private IPs.
pub fn is_public_mint_url(raw: &str) -> bool {
    let Some(normalized) = normalize_mint_url(raw) else {
        return false;
    };
    let Ok(url) = Url::parse(&normalized) else {
        return false;
    };
    if url.scheme() != "https" {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    let host = host.to_ascii_lowercase();
    if host == "testnut.cashu.space"
        || host == "localhost"
        || host.ends_with(".local")
        || host.ends_with(".localhost")
    {
        return false;
    }
    if let Ok(ip) = host.parse::<Ipv4Addr>() {
        let [a, b, _, _] = ip.octets();
        if a == 0
            || a == 10
            || a == 127
            || (a == 169 && b == 254)
            || (a == 172 && (16..=31).contains(&b))
            || (a == 192 && b == 168)
            || (a == 100 && (64..=127).contains(&b))
            || a >= 224
        {
            return false;
        }
    }
    true
}

/// Normalize a seller pubkey from hex or `npub1...` into 64-char lowercase hex.
pub fn normalize_seller_pubkey(input: &str) -> Option<String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with("npub1") {
        let pk = PublicKey::from_bech32(trimmed).ok()?;
        return Some(pk.to_hex());
    }
    if trimmed.len() == 64 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Some(trimmed.to_ascii_lowercase());
    }
    None
}

fn tag_value(event: &Event, name: &str) -> Option<String> {
    for tag in event.tags.iter() {
        let slice = tag.as_slice();
        if slice.len() >= 2 && slice[0] == name {
            let val = slice[1].trim();
            if !val.is_empty() {
                return Some(val.to_string());
            }
        }
    }
    None
}

fn tag_values(event: &Event, name: &str) -> Vec<String> {
    let mut out = Vec::new();
    for tag in event.tags.iter() {
        let slice = tag.as_slice();
        if slice.len() >= 2 && slice[0] == name {
            let val = slice[1].trim();
            if !val.is_empty() {
                out.push(val.to_string());
            }
        }
    }
    out
}

fn has_tag_pair(event: &Event, name: &str, expected: &str) -> bool {
    event.tags.iter().any(|tag| {
        let slice = tag.as_slice();
        slice.len() >= 2 && slice[0] == name && slice[1].trim() == expected
    })
}

fn is_valid_compressed_pubkey_hex(hex_str: &str) -> bool {
    if hex_str.len() != 66 {
        return false;
    }
    if !(hex_str.starts_with("02") || hex_str.starts_with("03")) {
        return false;
    }
    hex::decode(hex_str)
        .ok()
        .and_then(|bytes| secp256k1::PublicKey::from_slice(&bytes).ok())
        .is_some()
}

/// Parse and strictly verify a kind `37196` Nostr VPN paid exit offer event.
pub fn parse_paid_exit_offer(event: &Event, now_sec: u64) -> Option<PaidExitOffer> {
    if event.kind != Kind::Custom(PAID_ROUTE_OFFER_KIND) {
        return None;
    }
    if event.verify().is_err() {
        return None;
    }
    let created_at = event.created_at.as_secs();
    if created_at > now_sec.saturating_add(FUTURE_SKEW_SECS) {
        return None;
    }
    let expiration = tag_value(event, "expiration").and_then(|v| v.parse::<u64>().ok());
    let expires_at = match expiration {
        Some(exp) if exp > 0 => {
            if exp <= now_sec {
                return None;
            }
            exp
        }
        _ => {
            if now_sec.saturating_sub(created_at) > OFFER_FALLBACK_TTL_SECS {
                return None;
            }
            created_at.saturating_add(3600)
        }
    };

    if !has_tag_pair(event, "app", "fips/paid-route-offer") {
        return None;
    }
    // `nostr-vpn` sellers reject protocol version "4"; require current version "5".
    let protocol_version = tag_value(event, "v")?;
    if protocol_version != "5" {
        return None;
    }
    if !has_tag_pair(event, "service", "internet_exit") {
        return None;
    }
    if let Some(payment) = tag_value(event, "payment") {
        if payment != "cashu_spilman" {
            return None;
        }
    }
    if !has_tag_pair(event, "ip", "ipv4") {
        return None;
    }

    let offer_id = tag_value(event, "d")?;
    let receiver_pubkey = tag_value(event, "receiver_pubkey")?.to_ascii_lowercase();
    if !is_valid_compressed_pubkey_hex(&receiver_pubkey) {
        return None;
    }

    let mut seen_mints = HashSet::new();
    let mut accepted_mints = Vec::new();
    for mint in tag_values(event, "mint") {
        if !is_public_mint_url(&mint) {
            continue;
        }
        if let Some(norm) = normalize_mint_url(&mint) {
            if seen_mints.insert(norm.clone()) {
                accepted_mints.push(norm);
            }
        }
    }
    if accepted_mints.is_empty() {
        return None;
    }

    let price_msat_per_gb = tag_value(event, "price_msat_per_gb")?.parse::<u64>().ok()?;
    let max_channel_capacity_sat = tag_value(event, "max_channel_capacity_sat")
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(1000)
        .max(1);
    let channel_expiry_secs = tag_value(event, "channel_expiry_secs")
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(86_400)
        .max(600);
    let free_probe_units = tag_value(event, "free_probe_units")
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0);
    let grace_units = tag_value(event, "grace_units")
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0);

    let seller_pubkey = event.pubkey.to_hex();
    let seller_npub = event.pubkey.to_bech32().ok()?;
    let country = tag_value(event, "country").map(|c| c.to_ascii_uppercase());
    let network_class = tag_value(event, "network_class");
    let asn = tag_value(event, "asn").and_then(|v| v.parse::<u32>().ok());
    let latency_ms = tag_value(event, "latency_ms").and_then(|v| v.parse::<u64>().ok());
    let fips_endpoints = tag_values(event, "fips_endpoint")
        .into_iter()
        .take(8)
        .collect();

    Some(PaidExitOffer {
        event_id: event.id.to_hex(),
        offer_id,
        seller_pubkey,
        seller_npub,
        receiver_pubkey,
        protocol_version,
        accepted_mints,
        price_msat_per_gb,
        max_channel_capacity_sat,
        channel_expiry_secs,
        free_probe_units,
        grace_units,
        country,
        network_class,
        asn,
        latency_ms,
        fips_endpoints,
        created_at,
        expires_at,
    })
}

/// Deduplicate verified kind `37196` offers by `seller_pubkey`, keeping the newest `created_at`.
pub fn deduplicate_offers(offers: impl IntoIterator<Item = PaidExitOffer>) -> Vec<PaidExitOffer> {
    let mut best: HashMap<String, PaidExitOffer> = HashMap::new();
    for offer in offers {
        match best.get(&offer.seller_pubkey) {
            Some(prev)
                if prev.created_at > offer.created_at
                    || (prev.created_at == offer.created_at && prev.event_id >= offer.event_id) => {
            }
            _ => {
                best.insert(offer.seller_pubkey.clone(), offer);
            }
        }
    }
    best.into_values().collect()
}

/// Aggregate kind `7368` `vpn.exit` rating facts.
///
/// Correctly handles both `nostr-identity` fact-op tags (`subject`, `rater`, `i`)
/// and legacy `p` tags without misreading sorted `["p", rater]` as a self-review.
pub fn aggregate_exit_ratings(
    events: &[Event],
    now_sec: u64,
    muted_authors: &HashSet<String>,
) -> HashMap<String, ExitRatingSummary> {
    aggregate_exit_ratings_trusted(events, now_sec, muted_authors, None)
}

/// Same as [`aggregate_exit_ratings`], optionally restricting raters to a direct-follow WoT
/// trust boundary (`trusted_authors`: root + followDistance <= 1, `nostr-vpn` parity).
pub fn aggregate_exit_ratings_trusted(
    events: &[Event],
    now_sec: u64,
    muted_authors: &HashSet<String>,
    trusted_authors: Option<&HashSet<String>>,
) -> HashMap<String, ExitRatingSummary> {
    // Latest vote per (author, subject)
    let mut latest_votes: HashMap<(String, String), (u64, String, i64)> = HashMap::new();

    for ev in events {
        if ev.kind != Kind::Custom(RATING_FACT_KIND) {
            continue;
        }
        if ev.verify().is_err() {
            continue;
        }
        let created_at = ev.created_at.as_secs();
        if created_at > now_sec.saturating_add(FUTURE_SKEW_SECS)
            || now_sec.saturating_sub(created_at) > RATING_MAX_AGE_SECS
        {
            continue;
        }

        let scope_ok = has_tag_pair(ev, "scope", EXIT_RATING_SCOPE)
            || has_tag_pair(ev, "i", EXIT_RATING_SCOPE);
        if !scope_ok {
            continue;
        }
        if let Some(ty) = tag_value(ev, "type") {
            if ty != "rating" {
                continue;
            }
        }

        let author = ev.pubkey.to_hex();
        if muted_authors.contains(&author) {
            continue;
        }
        if let Some(trusted) = trusted_authors {
            if !trusted.is_empty() && !trusted.contains(&author) {
                continue;
            }
        }
        if let Some(rater) = tag_value(ev, "rater").and_then(|r| normalize_seller_pubkey(&r)) {
            if rater != author {
                continue;
            }
        }

        // Prefer explicit `subject` tag; otherwise pick the first `p` tag distinct from author.
        let subject = tag_value(ev, "subject")
            .and_then(|s| normalize_seller_pubkey(&s))
            .or_else(|| {
                tag_values(ev, "p")
                    .into_iter()
                    .filter_map(|p| normalize_seller_pubkey(&p))
                    .find(|p| p != &author)
            });
        let Some(subject) = subject else {
            continue;
        };
        if subject == author {
            continue;
        }

        let Some(raw_rating) = tag_value(ev, "rating").and_then(|v| v.parse::<i64>().ok()) else {
            continue;
        };
        let rating = raw_rating.clamp(-100, 100);
        let ev_id = ev.id.to_hex();

        let key = (author, subject);
        match latest_votes.get(&key) {
            Some((prev_ts, prev_id, _))
                if *prev_ts > created_at || (*prev_ts == created_at && *prev_id >= ev_id) => {}
            _ => {
                latest_votes.insert(key, (created_at, ev_id, rating));
            }
        }
    }

    let mut by_subject: HashMap<String, (i64, usize, u64)> = HashMap::new();
    for ((_author, subject), (ts, _id, rating)) in latest_votes {
        if rating == 0 {
            continue; // explicit withdrawal
        }
        let entry = by_subject.entry(subject).or_insert((0, 0, 0));
        entry.0 += rating;
        entry.1 += 1;
        entry.2 = entry.2.max(ts);
    }

    by_subject
        .into_iter()
        .map(|(subject_pubkey, (sum, count, latest_created_at))| {
            let score = ((sum as f64) / (count as f64)).round() as i64;
            (
                subject_pubkey.clone(),
                ExitRatingSummary {
                    subject_pubkey,
                    score,
                    rater_count: count,
                    latest_created_at,
                },
            )
        })
        .collect()
}

/// Rank exit offers for automatic multi-exit selection with geographic diversity.
pub fn rank_automatic_exit_offers(
    offers: &[PaidExitOffer],
    ratings: &HashMap<String, ExitRatingSummary>,
    preferred_sellers: &[String],
    failed_cooldown_until_ms: &HashMap<String, u64>,
    now_ms: u64,
    max_price_msat_per_gb: u64,
) -> Vec<PaidExitOffer> {
    if offers.is_empty() {
        return Vec::new();
    }
    let preferred_set: HashSet<String> = preferred_sellers
        .iter()
        .filter_map(|s| normalize_seller_pubkey(s))
        .collect();

    let eligible: Vec<PaidExitOffer> = offers
        .iter()
        .filter(|o| {
            preferred_set.contains(&o.seller_pubkey)
                || (o.price_msat_per_gb > 0 && o.price_msat_per_gb <= max_price_msat_per_gb)
        })
        .cloned()
        .collect();

    let mut ranked = if eligible.is_empty() {
        offers.to_vec()
    } else {
        eligible
    };

    let rating_score = |seller: &str| -> i64 { ratings.get(seller).map(|r| r.score).unwrap_or(0) };
    let in_cooldown = |seller: &str| -> bool {
        failed_cooldown_until_ms.get(seller).copied().unwrap_or(0) > now_ms
    };

    ranked.sort_by(|a, b| {
        let a_pref = preferred_set.contains(&a.seller_pubkey);
        let b_pref = preferred_set.contains(&b.seller_pubkey);
        b_pref
            .cmp(&a_pref)
            .then_with(|| in_cooldown(&a.seller_pubkey).cmp(&in_cooldown(&b.seller_pubkey)))
            .then_with(|| {
                let a_ok = rating_score(&a.seller_pubkey) >= 0;
                let b_ok = rating_score(&b.seller_pubkey) >= 0;
                b_ok.cmp(&a_ok)
            })
            .then_with(|| rating_score(&b.seller_pubkey).cmp(&rating_score(&a.seller_pubkey)))
            .then_with(|| a.price_msat_per_gb.cmp(&b.price_msat_per_gb))
            .then_with(|| b.created_at.cmp(&a.created_at))
    });

    // Secondary geographic diversity: promote a different-country candidate to index 1.
    if ranked.len() > 2 {
        let first_country = ranked[0].country.clone();
        let first_price = ranked[0].price_msat_per_gb;
        let first_pref = preferred_set.contains(&ranked[0].seller_pubkey);
        let max_alt_price = first_price.saturating_mul(2).max(20_000);

        if let Some(ref fc) = first_country {
            if let Some(alt_idx) = ranked.iter().enumerate().skip(1).find_map(|(i, o)| {
                let distinct_country = o
                    .country
                    .as_deref()
                    .is_some_and(|c| !c.is_empty() && c != fc);
                let pref_ok = !first_pref || preferred_set.contains(&o.seller_pubkey);
                if distinct_country
                    && !in_cooldown(&o.seller_pubkey)
                    && rating_score(&o.seller_pubkey) >= 0
                    && o.price_msat_per_gb <= max_alt_price
                    && pref_ok
                {
                    Some(i)
                } else {
                    None
                }
            }) {
                if alt_idx != 1 {
                    let chosen = ranked.remove(alt_idx);
                    ranked.insert(1, chosen);
                }
            }
        }
    }

    ranked
}

/// Query Nostr relays for live kind `37196` paid exit offers and kind `7368` exit ratings.
pub async fn discover_paid_exit_market(
    relays: &[String],
    timeout: Duration,
) -> Result<DiscoveredExitMarket> {
    let relay_list: Vec<String> = if relays.is_empty() {
        DEFAULT_EXIT_RELAYS
            .iter()
            .map(|s| (*s).to_string())
            .collect()
    } else {
        relays.to_vec()
    };

    let client = nostr_sdk::Client::default();
    let mut added = 0usize;
    for url in &relay_list {
        if client.add_relay(url).await.is_ok() {
            added += 1;
        }
    }
    if added == 0 {
        return Err(ExitError::Network(
            "no valid Nostr relays configured for exit discovery".into(),
        ));
    }
    client.connect().await;

    let now_sec = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    let offer_filter = Filter::new()
        .kind(Kind::Custom(PAID_ROUTE_OFFER_KIND))
        .limit(200);
    let rating_filter_i = Filter::new()
        .kind(Kind::Custom(RATING_FACT_KIND))
        .custom_tag(SingleLetterTag::lowercase(Alphabet::I), EXIT_RATING_SCOPE)
        .limit(500);

    let (offer_res, rating_res) = tokio::join!(
        client.fetch_events(offer_filter, timeout),
        client.fetch_events(rating_filter_i, timeout),
    );
    client.disconnect().await;

    let mut offers = Vec::new();
    if let Ok(events) = offer_res {
        for ev in events.into_iter() {
            if let Some(offer) = parse_paid_exit_offer(&ev, now_sec) {
                offers.push(offer);
            }
        }
    }
    let offers = deduplicate_offers(offers);

    let rating_events: Vec<Event> = rating_res
        .map(|ev| ev.into_iter().collect())
        .unwrap_or_default();
    let ratings = aggregate_exit_ratings(&rating_events, now_sec, &HashSet::new());

    Ok(DiscoveredExitMarket { offers, ratings })
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr::{EventBuilder, Keys, Tag, Timestamp};

    fn make_offer_event(
        keys: &Keys,
        version: &str,
        price: u64,
        country: &str,
        mint: &str,
        created_at: u64,
        expiration: u64,
    ) -> Event {
        let receiver_keys = Keys::generate();
        let receiver_pub = format!("02{}", receiver_keys.public_key().to_hex());
        let tags = vec![
            Tag::parse(["d", "exit-1"]).unwrap(),
            Tag::parse(["app", "fips/paid-route-offer"]).unwrap(),
            Tag::parse(["v", version]).unwrap(),
            Tag::parse(["service", "internet_exit"]).unwrap(),
            Tag::parse(["payment", "cashu_spilman"]).unwrap(),
            Tag::parse(["ip", "ipv4"]).unwrap(),
            Tag::parse(["receiver_pubkey", &receiver_pub]).unwrap(),
            Tag::parse(["mint", mint]).unwrap(),
            Tag::parse(["price_msat_per_gb", &price.to_string()]).unwrap(),
            Tag::parse(["max_channel_capacity_sat", "1000"]).unwrap(),
            Tag::parse(["channel_expiry_secs", "86400"]).unwrap(),
            Tag::parse(["free_probe_units", "1048576"]).unwrap(),
            Tag::parse(["grace_units", "262144"]).unwrap(),
            Tag::parse(["country", country]).unwrap(),
            Tag::parse(["expiration", &expiration.to_string()]).unwrap(),
        ];
        EventBuilder::new(Kind::Custom(PAID_ROUTE_OFFER_KIND), "")
            .tags(tags)
            .custom_created_at(Timestamp::from(created_at))
            .sign_with_keys(keys)
            .unwrap()
    }

    #[test]
    fn parses_v5_offer_and_rejects_v4_and_testnut() {
        let keys = Keys::generate();
        let now = 1_700_000_000;
        let ev_v5 = make_offer_event(
            &keys,
            "5",
            10_000,
            "de",
            "https://mint.example.com/",
            now,
            now + 3600,
        );
        let parsed = parse_paid_exit_offer(&ev_v5, now).expect("v5 offer should parse");
        assert_eq!(parsed.offer_id, "exit-1");
        assert_eq!(parsed.country.as_deref(), Some("DE"));
        assert_eq!(parsed.accepted_mints, vec!["https://mint.example.com"]);
        assert_eq!(parsed.price_msat_per_gb, 10_000);

        let ev_v4 = make_offer_event(
            &keys,
            "4",
            10_000,
            "de",
            "https://mint.example.com",
            now,
            now + 3600,
        );
        assert!(parse_paid_exit_offer(&ev_v4, now).is_none());

        let ev_testnut = make_offer_event(
            &keys,
            "5",
            10_000,
            "de",
            "https://testnut.cashu.space",
            now,
            now + 3600,
        );
        assert!(parse_paid_exit_offer(&ev_testnut, now).is_none());

        let ev_expired = make_offer_event(
            &keys,
            "5",
            10_000,
            "de",
            "https://mint.example.com",
            now - 4000,
            now - 1,
        );
        assert!(parse_paid_exit_offer(&ev_expired, now).is_none());
    }

    #[test]
    fn aggregates_ratings_with_sorted_p_tags_and_withdrawals() {
        let seller = Keys::generate();
        let rater1 = Keys::generate();
        let rater2 = Keys::generate();
        let now = 1_700_000_000;

        // Sort p tags alphabetically just like nostr-identity does
        let mut ps = [rater1.public_key().to_hex(), seller.public_key().to_hex()];
        ps.sort();

        let ev1 = EventBuilder::new(Kind::Custom(RATING_FACT_KIND), "")
            .tags([
                Tag::parse(["i", EXIT_RATING_SCOPE]).unwrap(),
                Tag::parse(["p", &ps[0]]).unwrap(),
                Tag::parse(["p", &ps[1]]).unwrap(),
                Tag::parse(["type", "rating"]).unwrap(),
                Tag::parse(["rater", &rater1.public_key().to_hex()]).unwrap(),
                Tag::parse(["subject", &seller.public_key().to_hex()]).unwrap(),
                Tag::parse(["rating", "80"]).unwrap(),
                Tag::parse(["scope", EXIT_RATING_SCOPE]).unwrap(),
            ])
            .custom_created_at(Timestamp::from(now - 100))
            .sign_with_keys(&rater1)
            .unwrap();

        let ev2 = EventBuilder::new(Kind::Custom(RATING_FACT_KIND), "")
            .tags([
                Tag::parse(["i", EXIT_RATING_SCOPE]).unwrap(),
                Tag::parse(["p", &seller.public_key().to_hex()]).unwrap(),
                Tag::parse(["rating", "40"]).unwrap(),
                Tag::parse(["scope", EXIT_RATING_SCOPE]).unwrap(),
            ])
            .custom_created_at(Timestamp::from(now - 50))
            .sign_with_keys(&rater2)
            .unwrap();

        // Rater2 withdraws rating with 0
        let ev2_withdraw = EventBuilder::new(Kind::Custom(RATING_FACT_KIND), "")
            .tags([
                Tag::parse(["i", EXIT_RATING_SCOPE]).unwrap(),
                Tag::parse(["p", &seller.public_key().to_hex()]).unwrap(),
                Tag::parse(["rating", "0"]).unwrap(),
                Tag::parse(["scope", EXIT_RATING_SCOPE]).unwrap(),
            ])
            .custom_created_at(Timestamp::from(now - 10))
            .sign_with_keys(&rater2)
            .unwrap();

        let ratings = aggregate_exit_ratings(&[ev1, ev2, ev2_withdraw], now, &HashSet::new());
        let summary = ratings.get(&seller.public_key().to_hex()).expect("rating");
        assert_eq!(summary.score, 80);
        assert_eq!(summary.rater_count, 1);
    }

    #[test]
    fn ranks_offers_with_country_diversity() {
        let now = 1_700_000_000;
        let k1 = Keys::generate();
        let k2 = Keys::generate();
        let k3 = Keys::generate();
        let o1 = parse_paid_exit_offer(
            &make_offer_event(&k1, "5", 10_000, "DE", "https://mint.a", now, now + 3600),
            now,
        )
        .unwrap();
        let o2 = parse_paid_exit_offer(
            &make_offer_event(&k2, "5", 11_000, "DE", "https://mint.a", now, now + 3600),
            now,
        )
        .unwrap();
        let o3 = parse_paid_exit_offer(
            &make_offer_event(&k3, "5", 15_000, "US", "https://mint.a", now, now + 3600),
            now,
        )
        .unwrap();

        let ranked = rank_automatic_exit_offers(
            &[o3.clone(), o2.clone(), o1.clone()],
            &HashMap::new(),
            &[],
            &HashMap::new(),
            now * 1000,
            AUTO_EXIT_MAX_PRICE_MSAT_PER_GB,
        );
        assert_eq!(ranked[0].seller_pubkey, o1.seller_pubkey);
        // US offer spliced into position 1 for country diversity over second DE offer
        assert_eq!(ranked[1].seller_pubkey, o3.seller_pubkey);
        assert_eq!(ranked[2].seller_pubkey, o2.seller_pubkey);
    }
}
