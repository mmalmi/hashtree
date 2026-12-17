//! `[paid_retrieval]` in the daemon's configuration.
//!
//! A section that is absent starts nothing. A section that is present takes
//! the defaults below for every value it leaves out; the reasons are in
//! `docs/paid-retrieval.md`, "Configuration".

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::{bail, Result};
use hashtree_fips_transport::PeerIdentity;
use hashtree_paid_retrieval::{BytePrice, ClientPolicy, LockKey, ProviderConfig, Tariff};
use serde::{Deserialize, Serialize};

/// Where the daemon keeps what paid retrieval must remember, in its data
/// directory: the provider ledger, the client accounts and the spent total.
pub const PAID_RETRIEVAL_DIR: &str = "paid-retrieval";

/// About 1 sat per 10 MiB, close to what cloud storage charges for egress;
/// 10 msat covers the work of one blob.
pub const DEFAULT_TARIFF: Tariff = Tariff {
    rate: BytePrice::new(1, 10 * 1024),
    min_msat: 10,
};
/// Five times the default price: ordinary providers are accepted, one that
/// asks more is declined.
pub const DEFAULT_MAX_TARIFF: Tariff = Tariff {
    rate: BytePrice::new(1, 2 * 1024),
    min_msat: 100,
};
pub const DEFAULT_TOPUP_SAT: u64 = 10;
pub const DEFAULT_MAX_PREPAID_MSAT: u64 = 21_000;
pub const DEFAULT_MAX_LOSS_MSAT: u64 = 10_000;
pub const DEFAULT_MAX_TOKEN_FEE_SAT: u64 = 2;
pub const DEFAULT_MAX_REDEEM_FEE_MSAT: u64 = 2_000;
/// A lifetime total, never reset by the daemon: raising it is an explicit act.
pub const DEFAULT_SPENDING_LIMIT_SAT: u64 = 1_000;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaidRetrievalConfig {
    /// Native issuer-local credit, including the private exchange on FIPS.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credit: Option<super::credit::CreditConfig>,
    /// Sell blobs from the local store. Absent: nothing is sold.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<PaidProviderConfig>,
    /// Buy blobs that no free route returned. Absent: nothing is bought.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client: Option<PaidClientConfig>,
    /// Reject plaintext, unencrypted tree nodes, bencode info dicts, and common
    /// unencrypted media/archive headers from being written to the local cache
    /// during paid forwarding or paid client retrieval.
    #[serde(default)]
    pub cache_ciphertext_only: bool,
}

impl PaidRetrievalConfig {
    pub fn is_unset(&self) -> bool {
        self.provider.is_none()
            && self.client.is_none()
            && self.credit.is_none()
            && !self.cache_ciphertext_only
    }

    /// Whether the free blob service must stop answering peers.
    pub fn paying_only(&self) -> bool {
        self.provider
            .as_ref()
            .is_some_and(|provider| provider.paying_only)
            || self
                .credit
                .as_ref()
                .is_some_and(|credit| credit.paying_only && credit.sell_sat.is_some())
    }

    /// Identities of the providers the client buys from.
    pub fn client_provider_npubs(&self) -> impl Iterator<Item = &str> {
        let providers = self.client.iter().flat_map(|client| &client.providers);
        providers
            .filter_map(|provider| provider.npub.as_deref())
            .chain(
                self.credit
                    .iter()
                    .flat_map(|credit| credit.providers.iter().map(String::as_str)),
            )
    }
}

/// `msat` for every `per_bytes` bytes, and at least `min_msat` per blob.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaidTariffConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub msat: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub per_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_msat: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaidProviderConfig {
    /// What a blob costs. Default: [`DEFAULT_TARIFF`], field by field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tariff: Option<PaidTariffConfig>,
    /// Mints whose tokens are accepted. Default: the mints the daemon's own
    /// Cashu wallet accepts (`[cashu] accepted_mints`).
    #[serde(default)]
    pub mints: Vec<String>,
    /// Smallest top-up accepted, in sat.
    #[serde(default = "smallest_topup_sat")]
    pub min_topup_sat: u64,
    /// Msat served before payment to an authenticated peer. Zero is prepay.
    #[serde(default)]
    pub grace_msat: u64,
    /// Directory of the ledger. Default: `paid-retrieval/ledger` in the data
    /// directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ledger_dir: Option<String>,
    /// Stop answering peers on the free blob service, so that a blob in the
    /// local store reaches them only through the paid one.
    #[serde(default)]
    pub paying_only: bool,
    /// Also sell through the HTTP listener, at `POST /paid-blob`. A buyer
    /// there is not authenticated and gets no grace.
    #[serde(default)]
    pub http: bool,
    /// A public key (33 bytes, hex) that tokens should be locked to, named
    /// in every quote. Unlocked tokens are accepted as well. Unset: none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lock: Option<String>,
    /// Enable budget-gated multihop HTL forwarding for local misses (`htl > 0`).
    #[serde(default)]
    pub forward: bool,
    /// Optional relay markup in msat added when serving upstream-forwarded blobs.
    #[serde(default)]
    pub forward_markup_msat: u64,
    /// Upper bound on incoming HTL accepted for paid forwarding (`1..=10`).
    #[serde(default = "default_forward_max_htl")]
    pub forward_max_htl: u8,
}

fn default_forward_max_htl() -> u8 {
    6
}

/// A Cashu token is whole sats, so one sat is the smallest top-up there is.
fn smallest_topup_sat() -> u64 {
    1
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaidClientConfig {
    /// The most this daemon may ever spend on retrieval, in sat.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spending_limit_sat: Option<u64>,
    /// The highest price accepted. Default: [`DEFAULT_MAX_TARIFF`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tariff: Option<PaidTariffConfig>,
    /// Mints the wallet may pay with. Default: the mints the daemon's own
    /// Cashu wallet accepts (`[cashu] accepted_mints`).
    #[serde(default)]
    pub mints: Vec<String>,
    /// Size of one top-up, in sat.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topup_sat: Option<u64>,
    /// The most one provider may hold in advance, in msat.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_prepaid_msat: Option<u64>,
    /// Loss after which a provider is no longer paid, in msat.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_loss_msat: Option<u64>,
    /// The most that creating one token may cost, in sat.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_token_fee_sat: Option<u64>,
    /// The most a provider may keep of one token for redeeming it, in msat.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_redeem_fee_msat: Option<u64>,
    /// Also pay for reads when the HTTP listener is not bound to loopback,
    /// that is for whoever can reach it.
    #[serde(default)]
    pub pay_for_remote_reads: bool,
    /// Also dynamically query connected FIPS peers over `hashtree.paid-blob/1`
    /// after free routes and explicit `providers` return no data (matching web).
    #[serde(default)]
    pub discover_fips_peers: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub providers: Vec<PaidProviderPeerConfig>,
}

/// One provider to buy from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaidProviderPeerConfig {
    /// The operator's name for it, shown in the status and to the wallet.
    pub name: String,
    /// Its FIPS identity. Set this or `url`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub npub: Option<String>,
    /// The base URL of its HTTP gateway. Set this or `npub`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

/// A validated `[paid_retrieval.provider]`.
#[derive(Debug, Clone)]
pub struct ProviderSettings {
    pub config: ProviderConfig,
    pub ledger_dir: PathBuf,
    pub paying_only: bool,
    pub http: bool,
    pub forward: bool,
    pub forward_markup_msat: u64,
    pub forward_max_htl: u8,
}

/// Where a provider of the client is reached.
#[derive(Debug, Clone)]
pub enum ProviderPlace {
    Fips {
        npub: String,
        identity: PeerIdentity,
    },
    Http {
        url: reqwest::Url,
    },
}

impl ProviderPlace {
    /// What the status shows and what names the saved account: the npub, or
    /// the gateway's endpoint URL.
    pub fn label(&self) -> String {
        match self {
            Self::Fips { npub, .. } => npub.clone(),
            Self::Http { url } => url.to_string(),
        }
    }
}

/// One validated provider of the client.
#[derive(Debug, Clone)]
pub struct ProviderPeer {
    pub name: String,
    pub place: ProviderPlace,
}

/// A validated `[paid_retrieval.client]`.
#[derive(Debug, Clone)]
pub struct ClientSettings {
    pub policy: ClientPolicy,
    pub spending_limit_sat: u64,
    pub pay_for_remote_reads: bool,
    pub discover_fips_peers: bool,
    pub providers: Vec<ProviderPeer>,
    /// Holds the spent total and one account file per provider.
    pub state_dir: PathBuf,
}

/// What the configuration asks the daemon to start.
#[derive(Debug, Clone)]
pub struct PaidRetrievalSettings {
    pub provider: Option<ProviderSettings>,
    pub client: Option<ClientSettings>,
    pub cache_ciphertext_only: bool,
}

impl PaidRetrievalSettings {
    /// `None` when the configuration asks for nothing. `wallet_mints` are
    /// the mints the daemon's own Cashu wallet accepts, the default of both
    /// sides.
    pub fn from_config(
        config: &PaidRetrievalConfig,
        wallet_mints: &[String],
        data_dir: &Path,
    ) -> Result<Option<Self>> {
        let state_dir = data_dir.join(PAID_RETRIEVAL_DIR);
        let provider = match &config.provider {
            Some(provider) => Some(provider_settings(provider, wallet_mints, &state_dir)?),
            None => None,
        };
        let client = match &config.client {
            // A policy without anyone to buy from registers nothing unless dynamic FIPS peer discovery is on.
            Some(client) if !client.providers.is_empty() || client.discover_fips_peers => {
                Some(client_settings(client, wallet_mints, state_dir)?)
            }
            _ => None,
        };
        Ok(match (&provider, &client) {
            (None, None) => None,
            _ => Some(Self {
                provider,
                client,
                cache_ciphertext_only: config.cache_ciphertext_only,
            }),
        })
    }
}

/// A tariff, each value it leaves out taken from `default`.
fn tariff_or(tariff: Option<&PaidTariffConfig>, default: Tariff) -> Tariff {
    let unset = PaidTariffConfig::default();
    let tariff = tariff.unwrap_or(&unset);
    Tariff {
        rate: BytePrice::new(
            tariff.msat.unwrap_or(default.rate.msat),
            tariff.per_bytes.unwrap_or(default.rate.per_bytes),
        ),
        min_msat: tariff.min_msat.unwrap_or(default.min_msat),
    }
}

/// The configured mints, or else the wallet's. A peer's list is never
/// trusted, so there is no other source.
fn mints_or_wallet(
    section: &str,
    mints: &[String],
    wallet_mints: &[String],
) -> Result<Vec<String>> {
    let chosen = |mints: &[String]| -> Vec<String> {
        let mut seen = HashSet::new();
        mints
            .iter()
            .map(|mint| mint.trim().to_string())
            .filter(|mint| !mint.is_empty() && seen.insert(mint.clone()))
            .collect()
    };
    let mut mints = chosen(mints);
    if mints.is_empty() {
        mints = chosen(wallet_mints);
    }
    if mints.is_empty() {
        bail!(
            "{section}.mints lists no mint and the Cashu wallet accepts none; \
             add one with `htree cashu mint add <url>`"
        );
    }
    Ok(mints)
}

fn provider_settings(
    provider: &PaidProviderConfig,
    wallet_mints: &[String],
    state_dir: &Path,
) -> Result<ProviderSettings> {
    let section = "paid_retrieval.provider";
    let tariff = tariff_or(provider.tariff.as_ref(), DEFAULT_TARIFF);
    let mints = mints_or_wallet(section, &provider.mints, wallet_mints)?;
    if tariff.rate.per_bytes == 0 {
        bail!("{section}.tariff.per_bytes must be at least 1");
    }
    if provider.min_topup_sat == 0 {
        bail!("{section}.min_topup_sat must be at least 1");
    }
    let ledger_dir = match provider.ledger_dir.as_deref().map(str::trim) {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => state_dir.join("ledger"),
    };
    let mut config = ProviderConfig::new(tariff, mints);
    config.min_topup_sat = provider.min_topup_sat;
    config.grace_msat = provider.grace_msat;
    config.lock = match provider.lock.as_deref().map(str::trim) {
        None | Some("") => None,
        Some(key) => Some(lock_key(key).ok_or_else(|| {
            anyhow::anyhow!("{section}.lock must be a compressed public key: 66 hex digits")
        })?),
    };
    Ok(ProviderSettings {
        config,
        ledger_dir,
        paying_only: provider.paying_only,
        http: provider.http,
        forward: provider.forward,
        forward_markup_msat: provider.forward_markup_msat,
        forward_max_htl: provider.forward_max_htl.clamp(1, 10),
    })
}

/// A compressed secp256k1 public key in hex.
fn lock_key(hex_key: &str) -> Option<LockKey> {
    let key: LockKey = hex::decode(hex_key).ok()?.try_into().ok()?;
    matches!(key[0], 0x02 | 0x03).then_some(key)
}

fn client_settings(
    client: &PaidClientConfig,
    wallet_mints: &[String],
    state_dir: PathBuf,
) -> Result<ClientSettings> {
    let section = "paid_retrieval.client";
    let spending_limit_sat = client
        .spending_limit_sat
        .unwrap_or(DEFAULT_SPENDING_LIMIT_SAT);
    let policy = ClientPolicy {
        max_tariff: tariff_or(client.max_tariff.as_ref(), DEFAULT_MAX_TARIFF),
        mints: mints_or_wallet(section, &client.mints, wallet_mints)?,
        topup_sat: client.topup_sat.unwrap_or(DEFAULT_TOPUP_SAT),
        max_prepaid_msat: client.max_prepaid_msat.unwrap_or(DEFAULT_MAX_PREPAID_MSAT),
        max_loss_msat: client.max_loss_msat.unwrap_or(DEFAULT_MAX_LOSS_MSAT),
        max_token_fee_sat: client
            .max_token_fee_sat
            .unwrap_or(DEFAULT_MAX_TOKEN_FEE_SAT),
        max_redeem_fee_msat: client
            .max_redeem_fee_msat
            .unwrap_or(DEFAULT_MAX_REDEEM_FEE_MSAT),
        // A time, not money: the library's deadline for one read or payment.
        request_timeout: ClientPolicy::default().request_timeout,
    };
    if policy.max_tariff.rate.per_bytes == 0 {
        bail!("{section}.max_tariff.per_bytes must be at least 1");
    }
    if policy.topup_sat == 0 {
        bail!("{section}.topup_sat must be at least 1");
    }
    if policy.topup_sat.saturating_mul(1_000) > policy.max_prepaid_msat {
        bail!("{section}.topup_sat is more than max_prepaid_msat allows a provider to hold");
    }
    let mut names = HashSet::new();
    let mut places = HashSet::new();
    let mut providers = Vec::with_capacity(client.providers.len());
    for provider in &client.providers {
        let name = provider.name.trim().to_string();
        if name.is_empty() {
            bail!("{section}.providers has an entry without a name");
        }
        let npub = provider.npub.as_deref().map(str::trim);
        let url = provider.url.as_deref().map(str::trim);
        let place = match (npub, url) {
            (Some(npub), None) => {
                let Ok(identity) = PeerIdentity::from_npub(npub) else {
                    bail!("{section}.providers: {name} has no valid npub");
                };
                let npub = npub.to_string();
                ProviderPlace::Fips { npub, identity }
            }
            (None, Some(url)) => match super::http::paid_blob_endpoint(url) {
                Ok(url) => ProviderPlace::Http { url },
                Err(error) => bail!("{section}.providers: {name}: {error}"),
            },
            _ => bail!("{section}.providers: {name} needs either npub or url"),
        };
        if !names.insert(name.clone()) || !places.insert(place.label()) {
            bail!("{section}.providers lists {name} or its address twice");
        }
        providers.push(ProviderPeer { name, place });
    }
    Ok(ClientSettings {
        policy,
        spending_limit_sat,
        pay_for_remote_reads: client.pay_for_remote_reads,
        discover_fips_peers: client.discover_fips_peers,
        providers,
        state_dir,
    })
}
