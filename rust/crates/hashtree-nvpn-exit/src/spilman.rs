//! Pure-Rust Cashu Spilman payment channels (`output_version = 2` / protocol `"5"`),
//! NUT-00 BDHKE, NUT-02 short keysets, NUT-09 change reclaim, NUT-10/11 P2PK+SIG_ALL,
//! NUT-28 P2BK blinding, and `cashuA`/`cashuB` token codecs.
//!
//! Wire-compatible with `nostr-vpn` (`nvpn-cdk-spilman`) and `iris-torrents` (`spilman.ts`)
//! without pulling in `cdk`.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::engine::general_purpose::{URL_SAFE, URL_SAFE_NO_PAD};
use base64::Engine;
use rand::RngCore;
use secp256k1::{ecdh::SharedSecret, Keypair, Message, PublicKey, Scalar, Secp256k1, SecretKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::discovery::normalize_mint_url;
use crate::{ExitError, Result};

const HASH_TO_CURVE_DOMAIN: &[u8] = b"Secp256k1_HashToCurve_Cashu_";
const CHANNEL_SECRET_DOMAIN: &[u8] = b"Cashu_Spilman_channel_secret_v1";
const STAGE1_P2BK_DOMAIN: &[u8] = b"Cashu_Spilman_P2BK_v1";
const STAGE2_EPHEMERAL_DOMAIN: &[u8] = b"Cashu_Spilman_P2BK_ephemeral_v1";
const NUT28_P2BK_DOMAIN: &[u8] = b"Cashu_P2BK_v1";

const MAX_STORED_RECLAIMS: usize = 64;
const MINT_HTTP_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CashuDleq {
    pub e: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub r: Option<String>,
    pub s: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CashuProof {
    pub amount: u64,
    pub id: String,
    pub secret: String,
    #[serde(rename = "C")]
    pub c: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub witness: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dleq: Option<CashuDleq>,
}

impl CashuProof {
    /// Canonical JSON representation with alphabetically sorted keys (`C, amount, dleq?, id, secret`)
    /// matching `serde_json::Value` serialization in `nostr-vpn`.
    pub fn to_canonical_json(&self) -> serde_json::Value {
        let mut map = serde_json::Map::new();
        map.insert("C".into(), serde_json::Value::String(self.c.clone()));
        map.insert(
            "amount".into(),
            serde_json::Value::Number(self.amount.into()),
        );
        if let Some(dleq) = &self.dleq {
            if let Some(r) = &dleq.r {
                let mut dm = serde_json::Map::new();
                dm.insert("e".into(), serde_json::Value::String(dleq.e.clone()));
                dm.insert("r".into(), serde_json::Value::String(r.clone()));
                dm.insert("s".into(), serde_json::Value::String(dleq.s.clone()));
                map.insert("dleq".into(), serde_json::Value::Object(dm));
            }
        }
        map.insert("id".into(), serde_json::Value::String(self.id.clone()));
        map.insert(
            "secret".into(),
            serde_json::Value::String(self.secret.clone()),
        );
        serde_json::Value::Object(map)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MintKeysetEntry {
    pub id: String,
    pub unit: String,
    pub active: bool,
    pub input_fee_ppk: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MintKeysetInfo {
    pub mint_url: String,
    pub keyset_id: String,
    pub unit: String,
    pub input_fee_ppk: u64,
    pub keys: BTreeMap<u64, String>,
    pub amounts_desc: Vec<u64>,
    pub all_keysets: HashMap<String, MintKeysetEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpilmanChannelParams {
    pub mint: String,
    pub unit: String,
    pub capacity: u64,
    pub funding_token_amount: u64,
    pub keyset_id: String,
    pub input_fee_ppk: u64,
    pub maximum_amount: u64,
    pub setup_timestamp: u64,
    pub sender_pubkey: String,
    pub receiver_pubkey: String,
    pub expiry_timestamp: u64,
    pub output_version: u8,
}

impl SpilmanChannelParams {
    /// Canonical JSON matching `cdk-spilman` (`serde_json::json!` alphabetical map).
    pub fn to_canonical_json(&self) -> serde_json::Value {
        let mut map = serde_json::Map::new();
        map.insert("capacity".into(), self.capacity.into());
        map.insert("expiry_timestamp".into(), self.expiry_timestamp.into());
        map.insert(
            "funding_token_amount".into(),
            self.funding_token_amount.into(),
        );
        map.insert("input_fee_ppk".into(), self.input_fee_ppk.into());
        map.insert("keyset_id".into(), self.keyset_id.clone().into());
        map.insert("maximum_amount".into(), self.maximum_amount.into());
        map.insert("mint".into(), self.mint.clone().into());
        if self.output_version >= 2 {
            map.insert("output_version".into(), (self.output_version as u64).into());
        }
        map.insert(
            "receiver_pubkey".into(),
            self.receiver_pubkey.clone().into(),
        );
        map.insert("sender_pubkey".into(), self.sender_pubkey.clone().into());
        map.insert("setup_timestamp".into(), self.setup_timestamp.into());
        map.insert("unit".into(), self.unit.clone().into());
        serde_json::Value::Object(map)
    }

    pub fn channel_id(&self, channel_secret_hex: &str) -> String {
        let mint = self.mint.trim_end_matches('/');
        let base = format!(
            "{mint}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{channel_secret_hex}",
            self.unit,
            self.capacity,
            self.funding_token_amount,
            self.keyset_id,
            self.input_fee_ppk,
            self.maximum_amount,
            self.setup_timestamp,
            self.sender_pubkey,
            self.receiver_pubkey,
            self.expiry_timestamp
        );
        let preimage = if self.output_version >= 2 {
            format!("nvpn-spilman-output-v2|{base}")
        } else {
            base
        };
        hex::encode(Sha256::digest(preimage.as_bytes()))
    }
}

#[derive(Debug, Clone)]
pub struct SignedCommitment {
    pub channel_id: String,
    pub balance: u64,
    pub signature: String,
}

#[derive(Debug, Clone)]
pub struct OpenedSpilmanChannel {
    pub channel_id: String,
    pub channel_secret_hex: String,
    pub sender_secret_hex: String,
    pub sender_pubkey_hex: String,
    pub params: SpilmanChannelParams,
    pub keyset: MintKeysetInfo,
    pub funding_proofs: Vec<CashuProof>,
    /// Leftover unlocked Cashu token (`cashuA...`) when input token exceeded needed funding.
    pub change_token: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SpilmanReclaimRecord {
    pub channel_id: String,
    pub mint_url: String,
    pub unit: String,
    pub keyset_id: String,
    pub input_fee_ppk: u64,
    pub capacity: u64,
    pub funding_token_amount: u64,
    pub setup_timestamp: u64,
    pub expiry_timestamp: u64,
    pub sender_secret_hex: String,
    pub sender_pubkey_hex: String,
    pub receiver_pubkey_hex: String,
    pub output_version: u8,
    pub last_paid_sat: u64,
    pub closed_at: Option<u64>,
    pub funding_proofs: Vec<CashuProof>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub maximum_amount: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub keyset_amounts_desc: Vec<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seller_pubkey: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offer_id: Option<String>,
    #[serde(default)]
    pub delivered_bytes: u64,
    #[serde(default)]
    pub price_msat_per_gb: u64,
    #[serde(default)]
    pub free_probe_units: u64,
}

/// Minimum acceptable seller channel expiry (5 minutes, `nostr-vpn` parity).
pub const PAID_ROUTE_MIN_CHANNEL_EXPIRY_SECS: u64 = 300;
/// Automatic channel capacity upper cap in sats.
pub const PAID_ROUTE_AUTO_MAX_CHANNEL_CAPACITY_SAT: u64 = 100;
/// Cold-start channel traffic budget (100 MiB, `nostr-vpn` parity).
pub const CHANNEL_TARGET_BYTES: u64 = 100 * 1024 * 1024;
/// Steady-state renewal horizon (1 hour, `nostr-vpn` parity).
pub const CHANNEL_TARGET_SECS: u64 = 60 * 60;
const MAX_COLLECTION_LIFETIME_SECS: u64 = 12 * 60 * 60;

/// Sellers stop routing and auto-collect before the buyer's unilateral refund locktime so they
/// have a retry window: 24h channels route for 12h, shorter channels for half their lifetime,
/// longer channels still cap at 12h (`nostr-vpn::paid_route_collection_after_secs` parity).
pub fn paid_route_collection_after_secs(refund_lifetime_secs: u64) -> u64 {
    (refund_lifetime_secs / 2).min(MAX_COLLECTION_LIFETIME_SECS)
}

/// Effective routing cutoff for a Spilman channel (never shortens the on-wire `expiry_timestamp`).
pub fn channel_routing_expires_at_unix(setup_timestamp: u64, expiry_timestamp: u64) -> u64 {
    if expiry_timestamp == 0 {
        return 0;
    }
    let lifetime = expiry_timestamp.saturating_sub(setup_timestamp);
    setup_timestamp.saturating_add(paid_route_collection_after_secs(lifetime))
}

/// Proactive renewal trigger (`nostr-vpn::buyer_session_needs_renewal` parity):
/// start preparing a replacement channel at 50% traffic credit consumed OR within 60s of the
/// seller's routing/collection cutoff (never looping on a 0-byte fresh open).
pub fn channel_needs_renewal(
    setup_timestamp: u64,
    expiry_timestamp: u64,
    capacity_sat: u64,
    price_msat_per_gb: u64,
    free_probe_units: u64,
    delivered_bytes: u64,
    now_sec: u64,
) -> bool {
    let capacity_msat = capacity_sat.saturating_mul(1_000);
    if capacity_msat == 0 {
        return false;
    }
    let routing_cutoff = channel_routing_expires_at_unix(setup_timestamp, expiry_timestamp);
    if routing_cutoff > 0 && routing_cutoff <= now_sec.saturating_add(60) {
        return true;
    }
    if delivered_bytes == 0 || price_msat_per_gb == 0 {
        return false;
    }
    let due_msat =
        crate::control::price_due_msat(delivered_bytes, free_probe_units, price_msat_per_gb);
    due_msat >= capacity_msat.div_ceil(2)
}

/// Refuse automatic renewal if the seller raised price or shrank expiry/probe/grace terms.
pub fn offer_terms_worsened(
    accepted_price_msat_per_gb: u64,
    accepted_free_probe_units: u64,
    accepted_grace_units: u64,
    live_price_msat_per_gb: u64,
    live_channel_expiry_secs: u64,
    live_free_probe_units: u64,
    live_grace_units: u64,
) -> bool {
    live_price_msat_per_gb > accepted_price_msat_per_gb
        || live_channel_expiry_secs < PAID_ROUTE_MIN_CHANNEL_EXPIRY_SECS
        || live_free_probe_units < accepted_free_probe_units
        || live_grace_units < accepted_grace_units
}

/// Traffic-aware Spilman channel capacity sizing (`nostr-vpn::recommended_capacity_sat` parity).
pub fn recommended_channel_capacity_sat(
    price_msat_per_gb: u64,
    max_channel_capacity_sat: u64,
    channel_expiry_secs: u64,
    observed_bytes: u64,
    observed_elapsed_secs: u64,
    wallet_balance_sat: Option<u64>,
    max_auto_cap_sat: u64,
) -> u64 {
    let max_cap = max_channel_capacity_sat.max(1).min(max_auto_cap_sat.max(1));
    let horizon = CHANNEL_TARGET_SECS.min(
        paid_route_collection_after_secs(if channel_expiry_secs > 0 {
            channel_expiry_secs
        } else {
            86_400
        })
        .max(60),
    );
    let mut traffic_bytes = u128::from(CHANNEL_TARGET_BYTES);
    if observed_bytes > 0 {
        let denom = u128::from(observed_elapsed_secs.max(60));
        let projected = u128::from(observed_bytes).saturating_mul(u128::from(horizon)) / denom;
        if projected > traffic_bytes {
            traffic_bytes = projected;
        }
    }
    let raw_sat = if price_msat_per_gb > 0 {
        u128::from(price_msat_per_gb)
            .saturating_mul(traffic_bytes)
            .div_ceil(1_000_000_000_u128 * 1_000_u128)
            .max(2) as u64
    } else {
        2
    };
    let mut cap = raw_sat.min(max_cap);
    if let Some(bal) = wallet_balance_sat {
        cap = cap.min(bal.max(1));
    }
    cap.max(1)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReclaimStatus {
    Reclaimed { token: String, amount_sat: u64 },
    NotSettledYet,
    NothingToReclaim,
    AlreadySpent,
}

#[derive(Debug, Clone)]
pub struct DecodedCashuToken {
    pub mint_url: String,
    pub unit: String,
    pub proofs: Vec<CashuProof>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct BlindedMessage {
    amount: u64,
    id: String,
    #[serde(rename = "B_")]
    b_blind: String,
}

#[derive(Debug, Clone, Deserialize)]
struct BlindSignature {
    amount: u64,
    id: String,
    #[serde(rename = "C_")]
    c_blind: String,
    #[serde(default)]
    dleq: Option<CashuDleq>,
}

#[derive(Debug, Clone)]
struct DeterministicOutput {
    amount: u64,
    index: usize,
    secret: String,
    blinding_scalar: SecretKey,
    blinded_message: BlindedMessage,
}

#[derive(Debug, Clone)]
struct SwapInputProof {
    amount: u64,
    id: String,
    secret: String,
    c: String,
    witness: Option<String>,
}

impl Serialize for SwapInputProof {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let len = if self.witness.is_some() { 5 } else { 4 };
        let mut map = serializer.serialize_map(Some(len))?;
        map.serialize_entry("amount", &self.amount)?;
        map.serialize_entry("id", &self.id)?;
        map.serialize_entry("secret", &self.secret)?;
        map.serialize_entry("C", &self.c)?;
        if let Some(w) = &self.witness {
            map.serialize_entry("witness", w)?;
        }
        map.end()
    }
}

/// NUT-00 `hash_to_curve(msg)`: maps arbitrary message bytes onto a secp256k1 point `Y`.
pub fn hash_to_curve(msg: &[u8]) -> Result<PublicKey> {
    let mut hasher = Sha256::new();
    hasher.update(HASH_TO_CURVE_DOMAIN);
    hasher.update(msg);
    let msg_hash = hasher.finalize();

    let mut preimage = [0u8; 36];
    preimage[..32].copy_from_slice(&msg_hash);
    let mut compressed = [0u8; 33];
    compressed[0] = 0x02;

    for counter in 0u32..65_536 {
        preimage[32..36].copy_from_slice(&counter.to_le_bytes());
        let digest = Sha256::digest(preimage);
        compressed[1..33].copy_from_slice(&digest);
        if let Ok(pk) = PublicKey::from_slice(&compressed) {
            return Ok(pk);
        }
    }
    Err(ExitError::Invalid(
        "hash_to_curve failed to find curve point".into(),
    ))
}

/// BDHKE blind: `B_ = Y + r*G`.
pub fn blind_message(secret: &[u8], r: &SecretKey) -> Result<String> {
    let secp = Secp256k1::new();
    let y = hash_to_curve(secret)?;
    let r_g = PublicKey::from_secret_key(&secp, r);
    let b_ = y
        .combine(&r_g)
        .map_err(|e| ExitError::Invalid(format!("blind_message combine failed: {e}")))?;
    Ok(hex::encode(b_.serialize()))
}

/// BDHKE unblind: `C = C_ - r*K`.
pub fn unblind_signature(
    c_blind_hex: &str,
    r: &SecretKey,
    mint_pubkey_hex: &str,
) -> Result<String> {
    let secp = Secp256k1::new();
    let c_blind = parse_pubkey(c_blind_hex)?;
    let k = parse_pubkey(mint_pubkey_hex)?;
    let r_k = k
        .mul_tweak(&secp, &Scalar::from(*r))
        .map_err(|e| ExitError::Invalid(format!("unblind mul_tweak failed: {e}")))?;
    let neg_r_k = r_k.negate(&secp);
    let c = c_blind
        .combine(&neg_r_k)
        .map_err(|e| ExitError::Invalid(format!("unblind combine failed: {e}")))?;
    Ok(hex::encode(c.serialize()))
}

fn parse_secret_key(hex_str: &str) -> Result<SecretKey> {
    let bytes = hex::decode(hex_str.trim())
        .map_err(|e| ExitError::Invalid(format!("invalid secret key hex: {e}")))?;
    SecretKey::from_slice(&bytes)
        .map_err(|e| ExitError::Invalid(format!("invalid secp256k1 secret key: {e}")))
}

fn parse_pubkey(hex_str: &str) -> Result<PublicKey> {
    let bytes = hex::decode(hex_str.trim())
        .map_err(|e| ExitError::Invalid(format!("invalid pubkey hex: {e}")))?;
    PublicKey::from_slice(&bytes)
        .map_err(|e| ExitError::Invalid(format!("invalid secp256k1 pubkey: {e}")))
}

fn random_secret_key() -> SecretKey {
    let mut rng = rand::thread_rng();
    loop {
        let mut bytes = [0u8; 32];
        rng.fill_bytes(&mut bytes);
        if let Ok(sk) = SecretKey::from_slice(&bytes) {
            return sk;
        }
    }
}

/// Compute Spilman channel secret matching `cdk_spilman::compute_channel_secret`:
/// `SHA256("Cashu_Spilman_channel_secret_v1" || SHA256(compressed_ECDH(my_sk, their_pk)))`.
pub fn compute_channel_secret_hex(my_secret_hex: &str, their_pubkey_hex: &str) -> Result<String> {
    let sk = parse_secret_key(my_secret_hex)?;
    let pk = parse_pubkey(their_pubkey_hex)?;
    // `SharedSecret::new` hashes the compressed shared point `(0x02|0x03 || x)` with SHA-256.
    let raw_ecdh = SharedSecret::new(&pk, &sk);
    let mut hasher = Sha256::new();
    hasher.update(CHANNEL_SECRET_DOMAIN);
    hasher.update(raw_ecdh.secret_bytes());
    Ok(hex::encode(hasher.finalize()))
}

/// BIP-340 parity-normalized pubkey tweak: if P has odd Y, negate P first, then add `t*G`.
fn derive_blinded_pubkey_hex(pubkey_hex: &str, tweak: &SecretKey) -> Result<String> {
    let secp = Secp256k1::new();
    let pt = parse_pubkey(pubkey_hex)?;
    let effective = if pt.serialize()[0] == 0x03 {
        pt.negate(&secp)
    } else {
        pt
    };
    let blinded = effective
        .add_exp_tweak(&secp, &Scalar::from(*tweak))
        .map_err(|e| ExitError::Invalid(format!("derive_blinded_pubkey failed: {e}")))?;
    Ok(hex::encode(blinded.serialize()))
}

/// BIP-340 parity-normalized tweaked Schnorr signing over a 32-byte digest.
fn sign_with_tweaked_key_hex(
    secret_hex: &str,
    msg_digest32: [u8; 32],
    tweak: &SecretKey,
) -> Result<String> {
    let secp = Secp256k1::new();
    let mut sk = parse_secret_key(secret_hex)?;
    let pk = PublicKey::from_secret_key(&secp, &sk);
    if pk.serialize()[0] == 0x03 {
        sk = sk.negate();
    }
    let tweaked = sk
        .add_tweak(&Scalar::from(*tweak))
        .map_err(|e| ExitError::Invalid(format!("tweaked secret key is zero: {e}")))?;
    let keypair = Keypair::from_secret_key(&secp, &tweaked);
    let msg = Message::from_digest(msg_digest32);
    let mut aux = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut aux);
    let sig = secp.sign_schnorr_with_aux_rand(&msg, &keypair, &aux);
    Ok(hex::encode(sig.as_ref()))
}

/// Stage-1 shared P2BK blinding scalar (`context` in `sender_stage1`, `receiver_stage1`, `sender_stage1_refund`).
fn derive_stage1_blinding_scalar(
    channel_secret_bytes: &[u8],
    channel_id: &str,
    context: &str,
) -> Result<SecretKey> {
    for retry in 0u32..256 {
        let mut h = Sha256::new();
        h.update(STAGE1_P2BK_DOMAIN);
        h.update(channel_secret_bytes);
        h.update(format!("{channel_id}|{context}|{retry}").as_bytes());
        let digest = h.finalize();
        if let Ok(sk) = SecretKey::from_slice(&digest) {
            return Ok(sk);
        }
    }
    Err(ExitError::Invalid(
        "failed to derive stage1 blinding scalar".into(),
    ))
}

/// Stage-2 per-output NUT-28 P2BK tweak scalar (`role` in `"sender"`, `"receiver"`).
fn derive_stage2_tweak_scalar(
    channel_secret_bytes: &[u8],
    channel_id: &str,
    role: &str,
    role_pubkey_hex: &str,
    amount: u64,
    index: usize,
) -> Result<SecretKey> {
    let secp = Secp256k1::new();
    let ctx = format!("{role}_stage2");
    let mut ephemeral = None;
    for retry in 0u32..256 {
        let mut h = Sha256::new();
        h.update(STAGE2_EPHEMERAL_DOMAIN);
        h.update(channel_secret_bytes);
        h.update(format!("{channel_id}|{ctx}|{amount}|{index}|{retry}").as_bytes());
        let digest = h.finalize();
        if let Ok(sk) = SecretKey::from_slice(&digest) {
            ephemeral = Some(sk);
            break;
        }
    }
    let e =
        ephemeral.ok_or_else(|| ExitError::Invalid("failed to derive stage2 ephemeral".into()))?;
    let role_pk = parse_pubkey(role_pubkey_hex)?;
    let shared_pt = role_pk
        .mul_tweak(&secp, &Scalar::from(e))
        .map_err(|err| ExitError::Invalid(format!("stage2 mul_tweak failed: {err}")))?;
    let zx = shared_pt.x_only_public_key().0.serialize();

    let mut base = Vec::with_capacity(NUT28_P2BK_DOMAIN.len() + 33);
    base.extend_from_slice(NUT28_P2BK_DOMAIN);
    base.extend_from_slice(&zx);
    base.push(0x00);

    let d0 = Sha256::digest(&base);
    if let Ok(sk) = SecretKey::from_slice(&d0) {
        return Ok(sk);
    }
    base.push(0xff);
    let d1 = Sha256::digest(&base);
    SecretKey::from_slice(&d1)
        .map_err(|_| ExitError::Invalid("failed to derive NUT-28 tweak scalar".into()))
}

/// Greedy largest-first split, returned **smallest-first** (ascending), matching `cdk-spilman`.
pub fn split_ordered_amounts(
    target: u64,
    keyset: &MintKeysetInfo,
    max_amount: u64,
) -> Result<Vec<u64>> {
    if target == 0 {
        return Ok(Vec::new());
    }
    let mut remaining = target;
    let mut counts: BTreeMap<u64, usize> = BTreeMap::new();
    let mut total_outputs = 0usize;
    for &denom in &keyset.amounts_desc {
        if denom == 0 || (max_amount > 0 && denom > max_amount) {
            continue;
        }
        let count = (remaining / denom) as usize;
        if count > 0 {
            total_outputs += count;
            if total_outputs > 10_000 {
                return Err(ExitError::Invalid(format!(
                    "target {target} requires too many Cashu outputs"
                )));
            }
            remaining %= denom;
            counts.insert(denom, count);
        }
    }
    if remaining != 0 {
        return Err(ExitError::Invalid(format!(
            "keyset {} cannot represent amount {target} (remainder {remaining})",
            keyset.keyset_id
        )));
    }
    let mut out = Vec::with_capacity(total_outputs);
    for (denom, count) in counts {
        for _ in 0..count {
            out.push(denom);
        }
    }
    Ok(out)
}

/// Net value after spending a set of outputs minted from `nominal` on `keyset`.
pub fn value_after_fees(nominal: u64, keyset: &MintKeysetInfo, max_amount: u64) -> Result<u64> {
    if nominal == 0 {
        return Ok(0);
    }
    let amts = split_ordered_amounts(nominal, keyset, max_amount)?;
    let fee = if keyset.input_fee_ppk == 0 {
        0
    } else {
        ((keyset.input_fee_ppk as u128) * (amts.len() as u128)).div_ceil(1000) as u64
    };
    Ok(nominal.saturating_sub(fee))
}

/// Smallest nominal `>= target_balance` whose `value_after_fees(nominal) >= target_balance`.
pub fn inverse_value_after_fees(
    target_balance: u64,
    keyset: &MintKeysetInfo,
    max_amount: u64,
) -> Result<u64> {
    if target_balance == 0 || keyset.input_fee_ppk == 0 {
        return Ok(target_balance);
    }
    for nominal in target_balance..=target_balance.saturating_add(100_000) {
        if value_after_fees(nominal, keyset, max_amount)? >= target_balance {
            return Ok(nominal);
        }
    }
    Err(ExitError::Invalid(format!(
        "could not compute inverse fee for target {target_balance}"
    )))
}

/// Input fee in whole sats for spending a set of proofs (`ceil(sum(ppk) / 1000)`).
pub fn compute_input_fee_sat(proofs: &[CashuProof], keyset: &MintKeysetInfo) -> u64 {
    let total_ppk: u128 = proofs
        .iter()
        .map(|p| {
            keyset
                .all_keysets
                .get(&p.id)
                .map(|k| k.input_fee_ppk)
                .unwrap_or_else(|| {
                    if p.id == keyset.keyset_id {
                        keyset.input_fee_ppk
                    } else {
                        0
                    }
                }) as u128
        })
        .sum();
    if total_ppk == 0 {
        0
    } else {
        total_ppk.div_ceil(1000) as u64
    }
}

fn deterministic_nonce_and_blinding(
    channel_secret_bytes: &[u8],
    channel_id: &str,
    context: &str,
    amount: u64,
    index: usize,
) -> Result<(String, SecretKey)> {
    let mut nh = Sha256::new();
    nh.update(channel_secret_bytes);
    nh.update(format!("{channel_id}|{context}|{amount}|nonce|{index}").as_bytes());
    let nonce = hex::encode(nh.finalize());

    let mut bh = Sha256::new();
    bh.update(channel_secret_bytes);
    bh.update(format!("{channel_id}|{context}|{amount}|blinding|{index}").as_bytes());
    let b_digest = bh.finalize();
    let blinding = SecretKey::from_slice(&b_digest)
        .map_err(|_| ExitError::Invalid("invalid deterministic blinding scalar".into()))?;
    Ok((nonce, blinding))
}

fn build_funding_outputs(
    params: &SpilmanChannelParams,
    keyset: &MintKeysetInfo,
    channel_secret_bytes: &[u8],
    channel_id: &str,
) -> Result<Vec<DeterministicOutput>> {
    let sender_tweak =
        derive_stage1_blinding_scalar(channel_secret_bytes, channel_id, "sender_stage1")?;
    let receiver_tweak =
        derive_stage1_blinding_scalar(channel_secret_bytes, channel_id, "receiver_stage1")?;
    let refund_tweak =
        derive_stage1_blinding_scalar(channel_secret_bytes, channel_id, "sender_stage1_refund")?;

    let blinded_sender = derive_blinded_pubkey_hex(&params.sender_pubkey, &sender_tweak)?;
    let blinded_receiver = derive_blinded_pubkey_hex(&params.receiver_pubkey, &receiver_tweak)?;
    let blinded_refund = derive_blinded_pubkey_hex(&params.sender_pubkey, &refund_tweak)?;

    let amounts =
        split_ordered_amounts(params.funding_token_amount, keyset, params.maximum_amount)?;
    let mut denom_counts: HashMap<u64, usize> = HashMap::new();
    let mut out = Vec::with_capacity(amounts.len());

    for amount in amounts {
        let index = *denom_counts.entry(amount).or_insert(0);
        *denom_counts.get_mut(&amount).unwrap() += 1;
        let (nonce, blinding_scalar) = deterministic_nonce_and_blinding(
            channel_secret_bytes,
            channel_id,
            "funding",
            amount,
            index,
        )?;
        // Exact JSON key order: data, nonce, tags (matching serde_json::json! alphabetical order)
        let secret = format!(
            r#"["P2PK",{{"data":"{blinded_sender}","nonce":"{nonce}","tags":[["pubkeys","{blinded_receiver}"],["locktime","{}"],["n_sigs","2"],["refund","{blinded_refund}"],["n_sigs_refund","1"],["sigflag","SIG_ALL"]]}}]"#,
            params.expiry_timestamp
        );
        let b_blind = blind_message(secret.as_bytes(), &blinding_scalar)?;
        out.push(DeterministicOutput {
            amount,
            index,
            secret,
            blinding_scalar,
            blinded_message: BlindedMessage {
                amount,
                id: params.keyset_id.clone(),
                b_blind,
            },
        });
    }
    Ok(out)
}

fn build_stage2_context_outputs(
    params: &SpilmanChannelParams,
    keyset: &MintKeysetInfo,
    channel_secret_bytes: &[u8],
    channel_id: &str,
    role: &str,
    nominal: u64,
) -> Result<Vec<DeterministicOutput>> {
    if nominal == 0 {
        return Ok(Vec::new());
    }
    let role_pubkey = if role == "receiver" {
        &params.receiver_pubkey
    } else {
        &params.sender_pubkey
    };
    let amounts = split_ordered_amounts(nominal, keyset, params.maximum_amount)?;
    let mut denom_counts: HashMap<u64, usize> = HashMap::new();
    let mut out = Vec::with_capacity(amounts.len());

    for amount in amounts {
        let index = *denom_counts.entry(amount).or_insert(0);
        *denom_counts.get_mut(&amount).unwrap() += 1;
        let (nonce, blinding_scalar) = deterministic_nonce_and_blinding(
            channel_secret_bytes,
            channel_id,
            role,
            amount,
            index,
        )?;
        let tweak = derive_stage2_tweak_scalar(
            channel_secret_bytes,
            channel_id,
            role,
            role_pubkey,
            amount,
            index,
        )?;
        let blinded_pk = derive_blinded_pubkey_hex(role_pubkey, &tweak)?;
        let tags_literal = if params.output_version >= 2 {
            "[]"
        } else {
            "null"
        };
        let secret = format!(
            r#"["P2PK",{{"data":"{blinded_pk}","nonce":"{nonce}","tags":{tags_literal}}}]"#
        );
        let b_blind = blind_message(secret.as_bytes(), &blinding_scalar)?;
        out.push(DeterministicOutput {
            amount,
            index,
            secret,
            blinding_scalar,
            blinded_message: BlindedMessage {
                amount,
                id: params.keyset_id.clone(),
                b_blind,
            },
        });
    }
    Ok(out)
}

fn build_sig_all_messages(
    inputs: &[CashuProof],
    outputs: &[BlindedMessage],
) -> ([u8; 32], [u8; 32]) {
    let mut current = String::new();
    let mut nutshell = String::new();
    for p in inputs {
        current.push_str(&p.secret);
        current.push_str(&p.c);
        nutshell.push_str(&p.secret);
    }
    for o in outputs {
        current.push_str(&o.amount.to_string());
        current.push_str(&o.b_blind);
        nutshell.push_str(&o.b_blind);
    }
    (
        Sha256::digest(current.as_bytes()).into(),
        Sha256::digest(nutshell.as_bytes()).into(),
    )
}

/// Sign a Spilman commitment for `balance` sats (`0..=params.capacity`).
pub fn sign_spilman_commitment(
    params: &SpilmanChannelParams,
    keyset: &MintKeysetInfo,
    channel_secret_hex: &str,
    channel_id: &str,
    sender_secret_hex: &str,
    funding_proofs: &[CashuProof],
    balance: u64,
) -> Result<SignedCommitment> {
    if balance > params.capacity {
        return Err(ExitError::Invalid(format!(
            "balance {balance} exceeds channel capacity {}",
            params.capacity
        )));
    }
    let channel_secret_bytes = hex::decode(channel_secret_hex)
        .map_err(|e| ExitError::Invalid(format!("invalid channel secret hex: {e}")))?;
    let after_stage1 =
        value_after_fees(params.funding_token_amount, keyset, params.maximum_amount)?;
    let receiver_nominal = inverse_value_after_fees(balance, keyset, params.maximum_amount)?;
    if receiver_nominal > after_stage1 {
        return Err(ExitError::Invalid(format!(
            "receiver nominal {receiver_nominal} exceeds after_stage1 {after_stage1}"
        )));
    }
    let sender_nominal = after_stage1 - receiver_nominal;

    let receiver_outputs = build_stage2_context_outputs(
        params,
        keyset,
        &channel_secret_bytes,
        channel_id,
        "receiver",
        receiver_nominal,
    )?;
    let sender_outputs = build_stage2_context_outputs(
        params,
        keyset,
        &channel_secret_bytes,
        channel_id,
        "sender",
        sender_nominal,
    )?;

    // Concatenate receiver then sender and stable-sort by amount ascending.
    let mut combined: Vec<BlindedMessage> =
        Vec::with_capacity(receiver_outputs.len() + sender_outputs.len());
    for o in receiver_outputs {
        combined.push(o.blinded_message);
    }
    for o in sender_outputs {
        combined.push(o.blinded_message);
    }
    combined.sort_by_key(|o| o.amount);

    let (current_digest, nutshell_digest) = build_sig_all_messages(funding_proofs, &combined);
    let stage1_tweak =
        derive_stage1_blinding_scalar(&channel_secret_bytes, channel_id, "sender_stage1")?;
    let current_sig = sign_with_tweaked_key_hex(sender_secret_hex, current_digest, &stage1_tweak)?;
    let signature = if params.output_version >= 2 {
        let nutshell_sig =
            sign_with_tweaked_key_hex(sender_secret_hex, nutshell_digest, &stage1_tweak)?;
        format!("sigall-compat-v1:{current_sig}:{nutshell_sig}")
    } else {
        current_sig
    };

    Ok(SignedCommitment {
        channel_id: channel_id.to_string(),
        balance,
        signature,
    })
}

/// Encode unlocked proofs as a `cashuA...` V3 Cashu token.
pub fn encode_cashu_a_token(mint_url: &str, proofs: &[CashuProof], unit: &str) -> Result<String> {
    let payload = serde_json::json!({
        "token": [{
            "mint": mint_url.trim_end_matches('/'),
            "proofs": proofs,
        }],
        "unit": unit,
    });
    let bytes = serde_json::to_vec(&payload)
        .map_err(|e| ExitError::Invalid(format!("failed to encode cashuA token: {e}")))?;
    Ok(format!("cashuA{}", URL_SAFE_NO_PAD.encode(bytes)))
}

fn decode_base64url_flexible(encoded: &str) -> Result<Vec<u8>> {
    let trimmed = encoded.trim();
    URL_SAFE_NO_PAD
        .decode(trimmed)
        .or_else(|_| URL_SAFE.decode(trimmed))
        .map_err(|e| ExitError::Invalid(format!("invalid base64url in Cashu token: {e}")))
}

/// Decode either `cashuA...` (JSON V3) or `cashuB...` (CBOR V4) token strings.
pub fn decode_cashu_token(raw: &str) -> Result<DecodedCashuToken> {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix("cashuA") {
        let bytes = decode_base64url_flexible(rest)?;
        let val: serde_json::Value = serde_json::from_slice(&bytes)
            .map_err(|e| ExitError::Invalid(format!("invalid cashuA JSON: {e}")))?;
        let unit = val["unit"].as_str().unwrap_or("sat").to_string();
        let entries = val["token"]
            .as_array()
            .ok_or_else(|| ExitError::Invalid("cashuA missing token array".into()))?;
        let first = entries
            .first()
            .ok_or_else(|| ExitError::Invalid("cashuA has empty token array".into()))?;
        let mint_url = first["mint"]
            .as_str()
            .and_then(normalize_mint_url)
            .ok_or_else(|| ExitError::Invalid("cashuA missing valid mint URL".into()))?;
        let proofs: Vec<CashuProof> = serde_json::from_value(first["proofs"].clone())
            .map_err(|e| ExitError::Invalid(format!("invalid cashuA proofs: {e}")))?;
        if proofs.is_empty() {
            return Err(ExitError::Invalid("cashuA token has no proofs".into()));
        }
        return Ok(DecodedCashuToken {
            mint_url,
            unit,
            proofs,
        });
    }

    if let Some(rest) = trimmed.strip_prefix("cashuB") {
        let bytes = decode_base64url_flexible(rest)?;
        let value: ciborium::Value = ciborium::from_reader(bytes.as_slice())
            .map_err(|e| ExitError::Invalid(format!("invalid cashuB CBOR: {e}")))?;
        let map = value
            .as_map()
            .ok_or_else(|| ExitError::Invalid("cashuB root is not a CBOR map".into()))?;

        let mut mint_raw: Option<String> = None;
        let mut unit = "sat".to_string();
        let mut token_groups: Option<&Vec<ciborium::Value>> = None;

        for (k, v) in map {
            match k.as_text() {
                Some("m") => mint_raw = v.as_text().map(|s| s.to_string()),
                Some("u") => {
                    if let Some(u) = v.as_text() {
                        unit = u.to_string();
                    }
                }
                Some("t") => token_groups = v.as_array(),
                _ => {}
            }
        }
        let mint_url = mint_raw
            .as_deref()
            .and_then(normalize_mint_url)
            .ok_or_else(|| ExitError::Invalid("cashuB missing valid mint URL".into()))?;
        let groups = token_groups
            .ok_or_else(|| ExitError::Invalid("cashuB missing token groups 't'".into()))?;

        let mut proofs = Vec::new();
        for g in groups {
            let gmap = g
                .as_map()
                .ok_or_else(|| ExitError::Invalid("cashuB group is not a map".into()))?;
            let mut ks_id: Option<String> = None;
            let mut gproofs: Option<&Vec<ciborium::Value>> = None;
            for (gk, gv) in gmap {
                match gk.as_text() {
                    Some("i") => {
                        if let Some(b) = gv.as_bytes() {
                            ks_id = Some(hex::encode(b));
                        } else if let Some(t) = gv.as_text() {
                            ks_id = Some(t.to_string());
                        }
                    }
                    Some("p") => gproofs = gv.as_array(),
                    _ => {}
                }
            }
            let ks_id =
                ks_id.ok_or_else(|| ExitError::Invalid("cashuB group missing 'i'".into()))?;
            let gproofs =
                gproofs.ok_or_else(|| ExitError::Invalid("cashuB group missing 'p'".into()))?;
            for p in gproofs {
                let pmap = p
                    .as_map()
                    .ok_or_else(|| ExitError::Invalid("cashuB proof is not a map".into()))?;
                let mut amount: Option<u64> = None;
                let mut secret: Option<String> = None;
                let mut c_hex: Option<String> = None;
                let mut witness: Option<String> = None;
                let mut dleq: Option<CashuDleq> = None;
                for (pk, pv) in pmap {
                    match pk.as_text() {
                        Some("a") => amount = pv.as_integer().and_then(|i| u64::try_from(i).ok()),
                        Some("s") => secret = pv.as_text().map(|s| s.to_string()),
                        Some("c") => {
                            if let Some(b) = pv.as_bytes() {
                                c_hex = Some(hex::encode(b));
                            } else if let Some(t) = pv.as_text() {
                                c_hex = Some(t.to_string());
                            }
                        }
                        Some("w") => witness = pv.as_text().map(|s| s.to_string()),
                        Some("d") => {
                            if let Some(dmap) = pv.as_map() {
                                let mut de = None;
                                let mut dr = None;
                                let mut ds = None;
                                for (dk, dv) in dmap {
                                    let hex_val = dv
                                        .as_bytes()
                                        .map(hex::encode)
                                        .or_else(|| dv.as_text().map(|s| s.to_string()));
                                    match dk.as_text() {
                                        Some("e") => de = hex_val,
                                        Some("r") => dr = hex_val,
                                        Some("s") => ds = hex_val,
                                        _ => {}
                                    }
                                }
                                if let (Some(e), Some(s)) = (de, ds) {
                                    dleq = Some(CashuDleq { e, r: dr, s });
                                }
                            }
                        }
                        _ => {}
                    }
                }
                proofs.push(CashuProof {
                    amount: amount
                        .ok_or_else(|| ExitError::Invalid("cashuB proof missing 'a'".into()))?,
                    id: ks_id.clone(),
                    secret: secret
                        .ok_or_else(|| ExitError::Invalid("cashuB proof missing 's'".into()))?,
                    c: c_hex
                        .ok_or_else(|| ExitError::Invalid("cashuB proof missing 'c'".into()))?,
                    witness,
                    dleq,
                });
            }
        }
        if proofs.is_empty() {
            return Err(ExitError::Invalid("cashuB token has no proofs".into()));
        }
        return Ok(DecodedCashuToken {
            mint_url,
            unit,
            proofs,
        });
    }

    Err(ExitError::Invalid(
        "Cashu token must start with cashuA or cashuB".into(),
    ))
}

/// Expand NUT-02 v2 16-hex short keyset IDs (prefix `01`/`02`) against all known mint keysets.
pub fn resolve_input_proof_keysets(
    proofs: &[CashuProof],
    keyset: &MintKeysetInfo,
) -> Vec<CashuProof> {
    proofs
        .iter()
        .cloned()
        .map(|mut p| {
            if !keyset.all_keysets.contains_key(&p.id)
                && p.id.len() == 16
                && (p.id.starts_with("01") || p.id.starts_with("02"))
            {
                if let Some(full) = keyset.all_keysets.keys().find(|k| k.starts_with(&p.id)) {
                    p.id = full.clone();
                }
            }
            p
        })
        .collect()
}

/// Select a minimal subset of proofs covering `min_funding_sat` after input swap fees.
pub fn select_proofs_for_min_funding(
    proofs: &[CashuProof],
    min_funding_sat: u64,
    keyset: &MintKeysetInfo,
) -> Result<(Vec<CashuProof>, Vec<CashuProof>)> {
    // 1. Prefer smallest single proof covering `min_funding_sat + fee`.
    let mut indexed: Vec<(usize, &CashuProof)> = proofs.iter().enumerate().collect();
    indexed.sort_by_key(|(_, p)| p.amount);

    for (idx, p) in &indexed {
        let fee = compute_input_fee_sat(&[(*p).clone()], keyset);
        if p.amount >= min_funding_sat.saturating_add(fee) {
            let selected = vec![(*p).clone()];
            let unused = proofs
                .iter()
                .enumerate()
                .filter(|(i, _)| i != idx)
                .map(|(_, pr)| pr.clone())
                .collect();
            return Ok((selected, unused));
        }
    }

    // 2. Accumulate ascending until sum - fee >= min_funding_sat, then prune largest redundant proofs.
    let mut picked_indices: Vec<usize> = Vec::new();
    let mut picked_proofs: Vec<CashuProof> = Vec::new();
    let mut sum = 0u64;
    for (idx, p) in &indexed {
        picked_indices.push(*idx);
        picked_proofs.push((*p).clone());
        sum = sum.saturating_add(p.amount);
        let fee = compute_input_fee_sat(&picked_proofs, keyset);
        if sum >= min_funding_sat.saturating_add(fee) {
            break;
        }
    }
    let fee = compute_input_fee_sat(&picked_proofs, keyset);
    if sum < min_funding_sat.saturating_add(fee) {
        return Err(ExitError::Funding(format!(
            "Cashu token balance ({sum} sat) insufficient for funding {min_funding_sat} sat (+ {fee} sat fee)"
        )));
    }

    // Greedily prune largest redundant proofs.
    loop {
        let mut pruned = false;
        let mut order: Vec<usize> = (0..picked_proofs.len()).collect();
        order.sort_by(|&a, &b| picked_proofs[b].amount.cmp(&picked_proofs[a].amount));
        for pos in order {
            if picked_proofs.len() <= 1 {
                break;
            }
            let cand_sum = sum - picked_proofs[pos].amount;
            let mut trial = picked_proofs.clone();
            trial.remove(pos);
            let cand_fee = compute_input_fee_sat(&trial, keyset);
            if cand_sum >= min_funding_sat.saturating_add(cand_fee) {
                sum = cand_sum;
                picked_proofs = trial;
                picked_indices.remove(pos);
                pruned = true;
                break;
            }
        }
        if !pruned {
            break;
        }
    }

    let picked_set: std::collections::HashSet<usize> = picked_indices.into_iter().collect();
    let unused = proofs
        .iter()
        .enumerate()
        .filter(|(i, _)| !picked_set.contains(i))
        .map(|(_, pr)| pr.clone())
        .collect();
    Ok((picked_proofs, unused))
}

fn mint_client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .timeout(MINT_HTTP_TIMEOUT)
        .build()
        .map_err(|e| ExitError::Mint(format!("failed to create HTTP client: {e}")))
}

/// Fetch active `sat` keyset + denomination pubkeys from a Cashu mint.
pub async fn fetch_mint_active_sat_keyset(mint_url: &str) -> Result<MintKeysetInfo> {
    let mint = normalize_mint_url(mint_url)
        .ok_or_else(|| ExitError::Mint(format!("invalid mint URL: {mint_url}")))?;
    let client = mint_client()?;

    #[derive(Deserialize)]
    struct KeysetsResp {
        keysets: Vec<KeysetWire>,
    }
    #[derive(Deserialize)]
    struct KeysetWire {
        id: String,
        unit: String,
        #[serde(default)]
        active: bool,
        #[serde(default)]
        input_fee_ppk: u64,
    }

    let keysets_resp: KeysetsResp = client
        .get(format!("{mint}/v1/keysets"))
        .send()
        .await
        .map_err(|e| ExitError::Mint(format!("GET {mint}/v1/keysets failed: {e}")))?
        .error_for_status()
        .map_err(|e| ExitError::Mint(format!("GET {mint}/v1/keysets status: {e}")))?
        .json()
        .await
        .map_err(|e| ExitError::Mint(format!("invalid /v1/keysets JSON: {e}")))?;

    let mut all_keysets = HashMap::new();
    let mut active_sat: Option<MintKeysetEntry> = None;
    for ks in keysets_resp.keysets {
        let entry = MintKeysetEntry {
            id: ks.id.clone(),
            unit: ks.unit.clone(),
            active: ks.active,
            input_fee_ppk: ks.input_fee_ppk,
        };
        if ks.active && ks.unit == "sat" && active_sat.is_none() {
            active_sat = Some(entry.clone());
        }
        all_keysets.insert(ks.id, entry);
    }
    let active = active_sat
        .ok_or_else(|| ExitError::Mint(format!("mint {mint} has no active sat keyset")))?;

    #[derive(Deserialize)]
    struct KeysResp {
        keysets: Vec<KeysetKeysWire>,
    }
    #[derive(Deserialize)]
    struct KeysetKeysWire {
        id: String,
        keys: HashMap<String, String>,
    }

    let keys_resp: KeysResp = client
        .get(format!("{mint}/v1/keys/{}", active.id))
        .send()
        .await
        .map_err(|e| ExitError::Mint(format!("GET {mint}/v1/keys/{} failed: {e}", active.id)))?
        .error_for_status()
        .map_err(|e| ExitError::Mint(format!("GET {mint}/v1/keys status: {e}")))?
        .json()
        .await
        .map_err(|e| ExitError::Mint(format!("invalid /v1/keys JSON: {e}")))?;

    let ks_keys = keys_resp
        .keysets
        .into_iter()
        .find(|k| k.id == active.id)
        .ok_or_else(|| {
            ExitError::Mint(format!("mint {mint} returned no keys for {}", active.id))
        })?;

    let mut keys = BTreeMap::new();
    for (amt_str, pk) in ks_keys.keys {
        if let Ok(amt) = amt_str.parse::<u64>() {
            if amt > 0 {
                keys.insert(amt, pk);
            }
        }
    }
    let mut amounts_desc: Vec<u64> = keys.keys().copied().collect();
    amounts_desc.sort_by(|a, b| b.cmp(a));
    if amounts_desc.is_empty() {
        return Err(ExitError::Mint(format!(
            "mint {mint} keyset has no denominations"
        )));
    }

    Ok(MintKeysetInfo {
        mint_url: mint,
        keyset_id: active.id,
        unit: active.unit,
        input_fee_ppk: active.input_fee_ppk,
        keys,
        amounts_desc,
        all_keysets,
    })
}

async fn mint_swap(
    mint_url: &str,
    inputs: &[SwapInputProof],
    outputs: &[BlindedMessage],
) -> Result<Vec<BlindSignature>> {
    let client = mint_client()?;
    #[derive(Serialize)]
    struct SwapReq<'a> {
        inputs: &'a [SwapInputProof],
        outputs: &'a [BlindedMessage],
    }
    #[derive(Deserialize)]
    struct SwapResp {
        signatures: Vec<BlindSignature>,
    }
    let resp = client
        .post(format!("{}/v1/swap", mint_url.trim_end_matches('/')))
        .json(&SwapReq { inputs, outputs })
        .send()
        .await
        .map_err(|e| ExitError::Mint(format!("POST /v1/swap failed: {e}")))?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        return Err(ExitError::Mint(format!("mint /v1/swap {status}: {body}")));
    }
    let parsed: SwapResp = resp
        .json()
        .await
        .map_err(|e| ExitError::Mint(format!("invalid /v1/swap response: {e}")))?;
    Ok(parsed.signatures)
}

async fn mint_restore(
    mint_url: &str,
    outputs: &[BlindedMessage],
) -> Result<(Vec<BlindedMessage>, Vec<BlindSignature>)> {
    let client = mint_client()?;
    #[derive(Serialize)]
    struct RestoreReq<'a> {
        outputs: &'a [BlindedMessage],
    }
    #[derive(Deserialize)]
    struct RestoreResp {
        #[serde(default)]
        outputs: Vec<BlindedMessage>,
        #[serde(default)]
        signatures: Vec<BlindSignature>,
    }
    let resp = client
        .post(format!("{}/v1/restore", mint_url.trim_end_matches('/')))
        .json(&RestoreReq { outputs })
        .send()
        .await
        .map_err(|e| ExitError::Mint(format!("POST /v1/restore failed: {e}")))?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        return Err(ExitError::Mint(format!(
            "mint /v1/restore {status}: {body}"
        )));
    }
    let parsed: RestoreResp = resp
        .json()
        .await
        .map_err(|e| ExitError::Mint(format!("invalid /v1/restore response: {e}")))?;
    Ok((parsed.outputs, parsed.signatures))
}

fn build_random_plain_outputs(
    amount: u64,
    keyset: &MintKeysetInfo,
) -> Result<Vec<(String, SecretKey, BlindedMessage)>> {
    if amount == 0 {
        return Ok(Vec::new());
    }
    let amts = split_ordered_amounts(amount, keyset, 0)?;
    let mut out = Vec::with_capacity(amts.len());
    let mut rng = rand::thread_rng();
    for amt in amts {
        let mut raw_secret = [0u8; 32];
        rng.fill_bytes(&mut raw_secret);
        let secret = hex::encode(raw_secret);
        let r = random_secret_key();
        let b_blind = blind_message(secret.as_bytes(), &r)?;
        out.push((
            secret,
            r,
            BlindedMessage {
                amount: amt,
                id: keyset.keyset_id.clone(),
                b_blind,
            },
        ));
    }
    Ok(out)
}

fn unblind_proofs(
    items: &[(String, SecretKey, BlindedMessage)],
    sigs: &[BlindSignature],
    keyset: &MintKeysetInfo,
) -> Result<Vec<CashuProof>> {
    if items.len() != sigs.len() {
        return Err(ExitError::Mint(format!(
            "mint returned {} signatures for {} outputs",
            sigs.len(),
            items.len()
        )));
    }
    let mut proofs = Vec::with_capacity(items.len());
    for ((secret, r, _bm), sig) in items.iter().zip(sigs.iter()) {
        let mint_pk = keyset.keys.get(&sig.amount).ok_or_else(|| {
            ExitError::Mint(format!("missing mint pubkey for amount {}", sig.amount))
        })?;
        let c = unblind_signature(&sig.c_blind, r, mint_pk)?;
        let dleq = sig.dleq.as_ref().map(|d| CashuDleq {
            e: d.e.clone(),
            r: Some(hex::encode(r.secret_bytes())),
            s: d.s.clone(),
        });
        proofs.push(CashuProof {
            amount: sig.amount,
            id: sig.id.clone(),
            secret: secret.clone(),
            c,
            witness: None,
            dleq,
        });
    }
    Ok(proofs)
}

/// Open a new Cashu Spilman channel (`output_version = 2`) by swapping `cashu_token`
/// at its mint into Stage-1 2-of-2 P2PK+locktime funding proofs.
pub async fn open_spilman_channel(
    cashu_token: &str,
    receiver_pubkey_hex: &str,
    max_capacity_sat: u64,
    expiry_secs: u64,
) -> Result<OpenedSpilmanChannel> {
    let decoded = decode_cashu_token(cashu_token)?;
    if decoded.unit != "sat" {
        return Err(ExitError::Funding(format!(
            "unsupported Cashu unit '{}' (expected 'sat')",
            decoded.unit
        )));
    }
    let keyset = fetch_mint_active_sat_keyset(&decoded.mint_url).await?;
    let resolved_inputs = resolve_input_proof_keysets(&decoded.proofs, &keyset);

    let total_input_sat: u64 = resolved_inputs.iter().map(|p| p.amount).sum();
    let base_fee = compute_input_fee_sat(&resolved_inputs, &keyset);
    let max_spendable = total_input_sat.saturating_sub(base_fee);
    if max_spendable == 0 {
        return Err(ExitError::Funding(
            "Cashu token has zero spendable balance after mint input fees".into(),
        ));
    }

    // Determine target capacity bounded by max_capacity_sat and available token balance.
    let mut target_capacity = max_capacity_sat.max(1);
    let mut funding_token_amount = 0u64;
    while target_capacity > 0 {
        let after_stage1_needed = inverse_value_after_fees(target_capacity, &keyset, 0)?;
        let min_funding = inverse_value_after_fees(after_stage1_needed, &keyset, 0)?;
        if min_funding <= max_spendable {
            funding_token_amount = min_funding;
            break;
        }
        target_capacity -= 1;
    }
    if target_capacity == 0 || funding_token_amount == 0 {
        return Err(ExitError::Funding(format!(
            "Cashu token ({total_input_sat} sat) cannot fund even 1 sat of Spilman capacity after two-stage fees"
        )));
    }

    let (selected_inputs, unused_inputs) =
        select_proofs_for_min_funding(&resolved_inputs, funding_token_amount, &keyset)?;
    let selected_sum: u64 = selected_inputs.iter().map(|p| p.amount).sum();
    let swap_fee = compute_input_fee_sat(&selected_inputs, &keyset);
    let net_from_selected = selected_sum
        .checked_sub(swap_fee)
        .ok_or_else(|| ExitError::Funding("selected proofs do not cover swap fee".into()))?;
    let change_from_swap = net_from_selected.saturating_sub(funding_token_amount);

    // Fresh sender keypair for this Spilman channel
    let secp = Secp256k1::new();
    let sender_sk = random_secret_key();
    let sender_pk = PublicKey::from_secret_key(&secp, &sender_sk);
    let sender_secret_hex = hex::encode(sender_sk.secret_bytes());
    let sender_pubkey_hex = hex::encode(sender_pk.serialize());
    let receiver_pubkey_norm = receiver_pubkey_hex.trim().to_ascii_lowercase();
    let channel_secret_hex = compute_channel_secret_hex(&sender_secret_hex, &receiver_pubkey_norm)?;
    let channel_secret_bytes = hex::decode(&channel_secret_hex).unwrap();

    let now_sec = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let expiry_timestamp = now_sec.saturating_add(expiry_secs.clamp(600, 86_400));

    let params = SpilmanChannelParams {
        mint: keyset.mint_url.clone(),
        unit: "sat".into(),
        capacity: target_capacity,
        funding_token_amount,
        keyset_id: keyset.keyset_id.clone(),
        input_fee_ppk: keyset.input_fee_ppk,
        maximum_amount: 0,
        setup_timestamp: now_sec,
        sender_pubkey: sender_pubkey_hex.clone(),
        receiver_pubkey: receiver_pubkey_norm,
        expiry_timestamp,
        output_version: 2,
    };
    let channel_id = params.channel_id(&channel_secret_hex);

    let funding_det = build_funding_outputs(&params, &keyset, &channel_secret_bytes, &channel_id)?;
    let change_plain = build_random_plain_outputs(change_from_swap, &keyset)?;

    let mut swap_outputs: Vec<BlindedMessage> =
        Vec::with_capacity(funding_det.len() + change_plain.len());
    for o in &funding_det {
        swap_outputs.push(o.blinded_message.clone());
    }
    for (_, _, bm) in &change_plain {
        swap_outputs.push(bm.clone());
    }

    let swap_inputs: Vec<SwapInputProof> = selected_inputs
        .iter()
        .map(|p| SwapInputProof {
            amount: p.amount,
            id: p.id.clone(),
            secret: p.secret.clone(),
            c: p.c.clone(),
            witness: p.witness.clone(),
        })
        .collect();

    let sigs = mint_swap(&keyset.mint_url, &swap_inputs, &swap_outputs).await?;
    if sigs.len() != swap_outputs.len() {
        return Err(ExitError::Mint(format!(
            "mint returned {} signatures for {} swap outputs",
            sigs.len(),
            swap_outputs.len()
        )));
    }

    let funding_items: Vec<(String, SecretKey, BlindedMessage)> = funding_det
        .into_iter()
        .map(|d| (d.secret, d.blinding_scalar, d.blinded_message))
        .collect();
    let funding_proofs = unblind_proofs(&funding_items, &sigs[..funding_items.len()], &keyset)?;
    let mut all_change_proofs = unused_inputs;
    if !change_plain.is_empty() {
        let minted_change = unblind_proofs(&change_plain, &sigs[funding_items.len()..], &keyset)?;
        all_change_proofs.extend(minted_change);
    }
    let change_token = if all_change_proofs.is_empty() {
        None
    } else {
        Some(encode_cashu_a_token(
            &keyset.mint_url,
            &all_change_proofs,
            "sat",
        )?)
    };

    Ok(OpenedSpilmanChannel {
        channel_id,
        channel_secret_hex,
        sender_secret_hex,
        sender_pubkey_hex,
        params,
        keyset,
        funding_proofs,
        change_token,
    })
}

impl OpenedSpilmanChannel {
    pub fn sign_commitment(&self, balance: u64) -> Result<SignedCommitment> {
        sign_spilman_commitment(
            &self.params,
            &self.keyset,
            &self.channel_secret_hex,
            &self.channel_id,
            &self.sender_secret_hex,
            &self.funding_proofs,
            balance,
        )
    }

    pub fn reclaim_record(
        &self,
        last_paid_sat: u64,
        closed_at: Option<u64>,
    ) -> SpilmanReclaimRecord {
        SpilmanReclaimRecord {
            channel_id: self.channel_id.clone(),
            mint_url: self.params.mint.clone(),
            unit: self.params.unit.clone(),
            keyset_id: self.params.keyset_id.clone(),
            input_fee_ppk: self.params.input_fee_ppk,
            capacity: self.params.capacity,
            funding_token_amount: self.params.funding_token_amount,
            setup_timestamp: self.params.setup_timestamp,
            expiry_timestamp: self.params.expiry_timestamp,
            sender_secret_hex: self.sender_secret_hex.clone(),
            sender_pubkey_hex: self.sender_pubkey_hex.clone(),
            receiver_pubkey_hex: self.params.receiver_pubkey.clone(),
            output_version: self.params.output_version,
            last_paid_sat,
            closed_at,
            funding_proofs: self.funding_proofs.clone(),
            maximum_amount: Some(self.params.maximum_amount),
            keyset_amounts_desc: self.keyset.amounts_desc.clone(),
            seller_pubkey: None,
            offer_id: None,
            delivered_bytes: 0,
            price_msat_per_gb: 0,
            free_probe_units: 0,
        }
    }
}

/// Reconstruct an `OpenedSpilmanChannel` completely offline (0 Cashu mint calls) from a persisted
/// `SpilmanReclaimRecord` so reconnects & restarts reuse locked sats without re-funding.
pub fn restore_spilman_channel(record: &SpilmanReclaimRecord) -> Result<OpenedSpilmanChannel> {
    let channel_secret_hex =
        compute_channel_secret_hex(&record.sender_secret_hex, &record.receiver_pubkey_hex)?;
    let amounts_desc = if !record.keyset_amounts_desc.is_empty() {
        let mut v = record.keyset_amounts_desc.clone();
        v.sort_by(|a, b| b.cmp(a));
        v
    } else {
        (0u32..24).rev().map(|i| 1u64 << i).collect()
    };
    let maximum_amount = record.maximum_amount.unwrap_or_else(|| {
        amounts_desc
            .iter()
            .copied()
            .next()
            .unwrap_or(64)
            .min(64)
            .max(1)
    });
    let keyset = MintKeysetInfo {
        mint_url: record.mint_url.trim_end_matches('/').to_string(),
        keyset_id: record.keyset_id.clone(),
        unit: record.unit.clone(),
        input_fee_ppk: record.input_fee_ppk,
        keys: BTreeMap::new(),
        amounts_desc,
        all_keysets: HashMap::new(),
    };
    let params = SpilmanChannelParams {
        mint: record.mint_url.trim_end_matches('/').to_string(),
        unit: record.unit.clone(),
        capacity: record.capacity,
        funding_token_amount: record.funding_token_amount,
        keyset_id: record.keyset_id.clone(),
        input_fee_ppk: record.input_fee_ppk,
        maximum_amount,
        setup_timestamp: record.setup_timestamp,
        sender_pubkey: record.sender_pubkey_hex.clone(),
        receiver_pubkey: record.receiver_pubkey_hex.clone(),
        expiry_timestamp: record.expiry_timestamp,
        output_version: record.output_version,
    };
    Ok(OpenedSpilmanChannel {
        channel_id: record.channel_id.clone(),
        channel_secret_hex,
        sender_secret_hex: record.sender_secret_hex.clone(),
        sender_pubkey_hex: record.sender_pubkey_hex.clone(),
        params,
        keyset,
        funding_proofs: record.funding_proofs.clone(),
        change_token: None,
    })
}

/// Attempt NUT-09 `/v1/restore` sender change reclaim after a cooperative close settles.
pub async fn reclaim_spilman_sender_change(record: &SpilmanReclaimRecord) -> Result<ReclaimStatus> {
    let keyset = fetch_mint_active_sat_keyset(&record.mint_url).await?;
    let channel_secret_hex =
        compute_channel_secret_hex(&record.sender_secret_hex, &record.receiver_pubkey_hex)?;
    let channel_secret_bytes = hex::decode(&channel_secret_hex).unwrap();

    let params = SpilmanChannelParams {
        mint: record.mint_url.clone(),
        unit: record.unit.clone(),
        capacity: record.capacity,
        funding_token_amount: record.funding_token_amount,
        keyset_id: record.keyset_id.clone(),
        input_fee_ppk: record.input_fee_ppk,
        maximum_amount: 0,
        setup_timestamp: record.setup_timestamp,
        sender_pubkey: record.sender_pubkey_hex.clone(),
        receiver_pubkey: record.receiver_pubkey_hex.clone(),
        expiry_timestamp: record.expiry_timestamp,
        output_version: record.output_version,
    };

    let after_stage1 = value_after_fees(params.funding_token_amount, &keyset, 0)?;
    let receiver_nominal = inverse_value_after_fees(record.last_paid_sat, &keyset, 0)?;
    let sender_nominal = after_stage1.saturating_sub(receiver_nominal);
    if sender_nominal == 0 {
        return Ok(ReclaimStatus::NothingToReclaim);
    }

    let sender_outputs = build_stage2_context_outputs(
        &params,
        &keyset,
        &channel_secret_bytes,
        &record.channel_id,
        "sender",
        sender_nominal,
    )?;
    if sender_outputs.is_empty() {
        return Ok(ReclaimStatus::NothingToReclaim);
    }

    let blinded: Vec<BlindedMessage> = sender_outputs
        .iter()
        .map(|o| o.blinded_message.clone())
        .collect();
    let (ret_outputs, ret_sigs) = mint_restore(&record.mint_url, &blinded).await?;
    if ret_sigs.is_empty() {
        return Ok(ReclaimStatus::NotSettledYet);
    }

    let by_b: HashMap<String, &DeterministicOutput> = sender_outputs
        .iter()
        .map(|o| (o.blinded_message.b_blind.to_ascii_lowercase(), o))
        .collect();

    let mut signed_inputs = Vec::new();
    let mut restored_proofs = Vec::new();
    for (out_bm, sig) in ret_outputs.iter().zip(ret_sigs.iter()) {
        let Some(det) = by_b.get(&out_bm.b_blind.to_ascii_lowercase()) else {
            continue;
        };
        let mint_pk = keyset.keys.get(&sig.amount).ok_or_else(|| {
            ExitError::Mint(format!("missing mint key for amount {}", sig.amount))
        })?;
        let c = unblind_signature(&sig.c_blind, &det.blinding_scalar, mint_pk)?;
        let tweak = derive_stage2_tweak_scalar(
            &channel_secret_bytes,
            &record.channel_id,
            "sender",
            &record.sender_pubkey_hex,
            det.amount,
            det.index,
        )?;
        let secret_hash: [u8; 32] = Sha256::digest(det.secret.as_bytes()).into();
        let p2pk_sig = sign_with_tweaked_key_hex(&record.sender_secret_hex, secret_hash, &tweak)?;
        let witness = format!(r#"{{"signatures":["{p2pk_sig}"]}}"#);

        let dleq = sig.dleq.as_ref().map(|d| CashuDleq {
            e: d.e.clone(),
            r: Some(hex::encode(det.blinding_scalar.secret_bytes())),
            s: d.s.clone(),
        });
        restored_proofs.push(CashuProof {
            amount: sig.amount,
            id: sig.id.clone(),
            secret: det.secret.clone(),
            c: c.clone(),
            witness: Some(witness.clone()),
            dleq,
        });
        signed_inputs.push(SwapInputProof {
            amount: sig.amount,
            id: sig.id.clone(),
            secret: det.secret.clone(),
            c,
            witness: Some(witness),
        });
    }

    if signed_inputs.is_empty() {
        return Ok(ReclaimStatus::NotSettledYet);
    }
    let gross: u64 = restored_proofs.iter().map(|p| p.amount).sum();
    let fee = compute_input_fee_sat(&restored_proofs, &keyset);
    let net = gross.saturating_sub(fee);
    if net == 0 {
        return Ok(ReclaimStatus::NothingToReclaim);
    }

    let plain_outputs = build_random_plain_outputs(net, &keyset)?;
    let swap_out: Vec<BlindedMessage> = plain_outputs.iter().map(|(_, _, bm)| bm.clone()).collect();
    match mint_swap(&record.mint_url, &signed_inputs, &swap_out).await {
        Ok(sigs) => {
            let proofs = unblind_proofs(&plain_outputs, &sigs, &keyset)?;
            let token = encode_cashu_a_token(&record.mint_url, &proofs, "sat")?;
            Ok(ReclaimStatus::Reclaimed {
                token,
                amount_sat: net,
            })
        }
        Err(ExitError::Mint(msg))
            if msg.to_ascii_lowercase().contains("already spent")
                || msg.contains("11001")
                || msg.contains("Token already spent") =>
        {
            Ok(ReclaimStatus::AlreadySpent)
        }
        Err(err) => Err(err),
    }
}

/// Unilateral refund of an expired Spilman channel (`now > expiry_timestamp`) via refund key.
pub async fn refund_expired_spilman_channel(
    record: &SpilmanReclaimRecord,
) -> Result<ReclaimStatus> {
    let now_sec = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    if now_sec <= record.expiry_timestamp {
        return Ok(ReclaimStatus::NotSettledYet);
    }
    if record.funding_proofs.is_empty() {
        return Ok(ReclaimStatus::NothingToReclaim);
    }
    let keyset = fetch_mint_active_sat_keyset(&record.mint_url).await?;
    let gross: u64 = record.funding_proofs.iter().map(|p| p.amount).sum();
    let fee = compute_input_fee_sat(&record.funding_proofs, &keyset);
    let net = gross.saturating_sub(fee);
    if net == 0 {
        return Ok(ReclaimStatus::NothingToReclaim);
    }

    let channel_secret_hex =
        compute_channel_secret_hex(&record.sender_secret_hex, &record.receiver_pubkey_hex)?;
    let channel_secret_bytes = hex::decode(&channel_secret_hex).unwrap();
    let refund_tweak = derive_stage1_blinding_scalar(
        &channel_secret_bytes,
        &record.channel_id,
        "sender_stage1_refund",
    )?;

    let plain_outputs = build_random_plain_outputs(net, &keyset)?;
    let swap_out: Vec<BlindedMessage> = plain_outputs.iter().map(|(_, _, bm)| bm.clone()).collect();
    let (current_digest, nutshell_digest) =
        build_sig_all_messages(&record.funding_proofs, &swap_out);

    for digest in [current_digest, nutshell_digest] {
        let sig = sign_with_tweaked_key_hex(&record.sender_secret_hex, digest, &refund_tweak)?;
        let witness = format!(r#"{{"signatures":["{sig}"]}}"#);
        let swap_inputs: Vec<SwapInputProof> = record
            .funding_proofs
            .iter()
            .enumerate()
            .map(|(i, p)| SwapInputProof {
                amount: p.amount,
                id: p.id.clone(),
                secret: p.secret.clone(),
                c: p.c.clone(),
                witness: if i == 0 { Some(witness.clone()) } else { None },
            })
            .collect();
        match mint_swap(&record.mint_url, &swap_inputs, &swap_out).await {
            Ok(sigs) => {
                let proofs = unblind_proofs(&plain_outputs, &sigs, &keyset)?;
                let token = encode_cashu_a_token(&record.mint_url, &proofs, "sat")?;
                return Ok(ReclaimStatus::Reclaimed {
                    token,
                    amount_sat: net,
                });
            }
            Err(ExitError::Mint(msg))
                if msg.to_ascii_lowercase().contains("already spent") || msg.contains("11001") =>
            {
                return Ok(ReclaimStatus::AlreadySpent);
            }
            Err(_) => continue,
        }
    }
    Ok(ReclaimStatus::NotSettledYet)
}

/// Durable on-disk store for Spilman channel reclaim records (`<data_dir>/nvpn-exit/reclaims.json`).
#[derive(Debug, Clone)]
pub struct FileReclaimStore {
    path: PathBuf,
}

impl FileReclaimStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn in_data_dir(data_dir: &Path) -> Self {
        Self::new(data_dir.join("nvpn-exit").join("reclaims.json"))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn load(&self) -> Result<Vec<SpilmanReclaimRecord>> {
        if !self.path.exists() {
            return Ok(Vec::new());
        }
        let bytes = fs::read(&self.path)?;
        let records: Vec<SpilmanReclaimRecord> = serde_json::from_slice(&bytes)
            .map_err(|e| ExitError::Invalid(format!("corrupt reclaim store: {e}")))?;
        Ok(records)
    }

    pub fn save(&self, records: &[SpilmanReclaimRecord]) -> Result<()> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
            }
        }
        let trimmed: &[SpilmanReclaimRecord] = if records.len() > MAX_STORED_RECLAIMS {
            &records[records.len() - MAX_STORED_RECLAIMS..]
        } else {
            records
        };
        let bytes = serde_json::to_vec_pretty(trimmed)
            .map_err(|e| ExitError::Invalid(format!("failed to serialize reclaim store: {e}")))?;
        let parent = self.path.parent().unwrap_or_else(|| Path::new("."));
        let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = tmp
                .as_file()
                .set_permissions(fs::Permissions::from_mode(0o600));
        }
        tmp.write_all(&bytes)?;
        tmp.as_file().sync_all()?;
        tmp.persist(&self.path)
            .map_err(|e| ExitError::Io(e.error))?;
        Ok(())
    }

    pub fn upsert(&self, record: SpilmanReclaimRecord) -> Result<()> {
        if record.capacity <= 1 && record.last_paid_sat >= 1 {
            return Ok(());
        }
        let mut list = self.load().unwrap_or_default();
        if let Some(existing) = list.iter_mut().find(|r| r.channel_id == record.channel_id) {
            *existing = record;
        } else {
            list.push(record);
        }
        self.save(&list)
    }

    pub fn remove(&self, channel_id: &str) -> Result<()> {
        let list = self.load().unwrap_or_default();
        let next: Vec<_> = list
            .into_iter()
            .filter(|r| r.channel_id != channel_id)
            .collect();
        self.save(&next)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dummy_keyset(fee_ppk: u64) -> MintKeysetInfo {
        let secp = Secp256k1::new();
        let sk = SecretKey::from_slice(&[7u8; 32]).unwrap();
        let pk_hex = hex::encode(PublicKey::from_secret_key(&secp, &sk).serialize());
        let mut keys = BTreeMap::new();
        for p in 0..12 {
            keys.insert(1u64 << p, pk_hex.clone());
        }
        let mut amounts_desc: Vec<u64> = keys.keys().copied().collect();
        amounts_desc.sort_by(|a, b| b.cmp(a));
        let mut all_keysets = HashMap::new();
        all_keysets.insert(
            "00ad268c4d1f5826".into(),
            MintKeysetEntry {
                id: "00ad268c4d1f5826".into(),
                unit: "sat".into(),
                active: true,
                input_fee_ppk: fee_ppk,
            },
        );
        MintKeysetInfo {
            mint_url: "https://mint.example.com".into(),
            keyset_id: "00ad268c4d1f5826".into(),
            unit: "sat".into(),
            input_fee_ppk: fee_ppk,
            keys,
            amounts_desc,
            all_keysets,
        }
    }

    #[test]
    fn bdhke_blind_and_unblind_roundtrip() {
        let secp = Secp256k1::new();
        let mint_sk = SecretKey::from_slice(&[3u8; 32]).unwrap();
        let mint_pk = PublicKey::from_secret_key(&secp, &mint_sk);
        let r = SecretKey::from_slice(&[5u8; 32]).unwrap();

        let secret = b"test-secret-message";
        let b_hex = blind_message(secret, &r).unwrap();
        let b_pt = parse_pubkey(&b_hex).unwrap();
        // Mint signs C_ = k * B_
        let c_blind = b_pt.mul_tweak(&secp, &Scalar::from(mint_sk)).unwrap();
        let c_hex = unblind_signature(
            &hex::encode(c_blind.serialize()),
            &r,
            &hex::encode(mint_pk.serialize()),
        )
        .unwrap();

        // Direct C = k * Y must match
        let y = hash_to_curve(secret).unwrap();
        let expected_c = y.mul_tweak(&secp, &Scalar::from(mint_sk)).unwrap();
        assert_eq!(c_hex, hex::encode(expected_c.serialize()));
    }

    #[test]
    fn channel_secret_is_symmetric_and_commitment_verifies() {
        let secp = Secp256k1::new();
        let sender_sk = SecretKey::from_slice(&[11u8; 32]).unwrap();
        let receiver_sk = SecretKey::from_slice(&[22u8; 32]).unwrap();
        let sender_pk = hex::encode(PublicKey::from_secret_key(&secp, &sender_sk).serialize());
        let receiver_pk = hex::encode(PublicKey::from_secret_key(&secp, &receiver_sk).serialize());
        let sender_sk_hex = hex::encode(sender_sk.secret_bytes());
        let receiver_sk_hex = hex::encode(receiver_sk.secret_bytes());

        let s1 = compute_channel_secret_hex(&sender_sk_hex, &receiver_pk).unwrap();
        let s2 = compute_channel_secret_hex(&receiver_sk_hex, &sender_pk).unwrap();
        assert_eq!(s1, s2);

        let keyset = dummy_keyset(100);
        let after1 = inverse_value_after_fees(8, &keyset, 0).unwrap();
        let funding = inverse_value_after_fees(after1, &keyset, 0).unwrap();
        assert!(funding >= 8);

        let params = SpilmanChannelParams {
            mint: keyset.mint_url.clone(),
            unit: "sat".into(),
            capacity: 8,
            funding_token_amount: funding,
            keyset_id: keyset.keyset_id.clone(),
            input_fee_ppk: keyset.input_fee_ppk,
            maximum_amount: 0,
            setup_timestamp: 1_700_000_000,
            sender_pubkey: sender_pk,
            receiver_pubkey: receiver_pk,
            expiry_timestamp: 1_700_086_400,
            output_version: 2,
        };
        let channel_id = params.channel_id(&s1);
        let channel_secret_bytes = hex::decode(&s1).unwrap();
        let funding_det =
            build_funding_outputs(&params, &keyset, &channel_secret_bytes, &channel_id).unwrap();
        let funding_proofs: Vec<CashuProof> = funding_det
            .iter()
            .map(|d| CashuProof {
                amount: d.amount,
                id: keyset.keyset_id.clone(),
                secret: d.secret.clone(),
                c: "02".to_string() + &"aa".repeat(32),
                witness: None,
                dleq: None,
            })
            .collect();

        let signed = sign_spilman_commitment(
            &params,
            &keyset,
            &s1,
            &channel_id,
            &sender_sk_hex,
            &funding_proofs,
            3,
        )
        .unwrap();
        assert!(signed.signature.starts_with("sigall-compat-v1:"));
        let parts: Vec<&str> = signed.signature.split(':').collect();
        assert_eq!(parts.len(), 3);
        assert_eq!(parts[1].len(), 128);
        assert_eq!(parts[2].len(), 128);

        // Verify BIP-340 Schnorr signature against Stage-1 blinded sender pubkey
        let stage1_tweak =
            derive_stage1_blinding_scalar(&channel_secret_bytes, &channel_id, "sender_stage1")
                .unwrap();
        let blinded_pk =
            parse_pubkey(&derive_blinded_pubkey_hex(&params.sender_pubkey, &stage1_tweak).unwrap())
                .unwrap();
        let (xonly, _) = blinded_pk.x_only_public_key();
        let sig_bytes = hex::decode(parts[1]).unwrap();
        let schnorr_sig = secp256k1::schnorr::Signature::from_slice(&sig_bytes).unwrap();

        let after_stage1 = value_after_fees(params.funding_token_amount, &keyset, 0).unwrap();
        let recv_nom = inverse_value_after_fees(3, &keyset, 0).unwrap();
        let send_nom = after_stage1 - recv_nom;
        let mut combined: Vec<BlindedMessage> = build_stage2_context_outputs(
            &params,
            &keyset,
            &channel_secret_bytes,
            &channel_id,
            "receiver",
            recv_nom,
        )
        .unwrap()
        .into_iter()
        .chain(
            build_stage2_context_outputs(
                &params,
                &keyset,
                &channel_secret_bytes,
                &channel_id,
                "sender",
                send_nom,
            )
            .unwrap(),
        )
        .map(|o| o.blinded_message)
        .collect();
        combined.sort_by_key(|o| o.amount);
        let (current_digest, _) = build_sig_all_messages(&funding_proofs, &combined);
        secp.verify_schnorr(&schnorr_sig, &Message::from_digest(current_digest), &xonly)
            .expect("BIP-340 Schnorr verification must succeed");
    }

    #[test]
    fn cashu_a_and_b_token_decode_roundtrip() {
        let proof = CashuProof {
            amount: 4,
            id: "00ad268c4d1f5826".into(),
            secret: "deadbeef".into(),
            c: "02".to_string() + &"11".repeat(32),
            witness: None,
            dleq: None,
        };
        let token_a =
            encode_cashu_a_token("https://mint.example.com/", &[proof.clone()], "sat").unwrap();
        let dec_a = decode_cashu_token(&token_a).unwrap();
        assert_eq!(dec_a.mint_url, "https://mint.example.com");
        assert_eq!(dec_a.proofs.len(), 1);
        assert_eq!(dec_a.proofs[0].amount, 4);

        // Construct a cashuB CBOR token and decode it
        let cbor_val = ciborium::Value::Map(vec![
            (
                ciborium::Value::Text("m".into()),
                ciborium::Value::Text("https://mint.example.com".into()),
            ),
            (
                ciborium::Value::Text("u".into()),
                ciborium::Value::Text("sat".into()),
            ),
            (
                ciborium::Value::Text("t".into()),
                ciborium::Value::Array(vec![ciborium::Value::Map(vec![
                    (
                        ciborium::Value::Text("i".into()),
                        ciborium::Value::Bytes(hex::decode("00ad268c4d1f5826").unwrap()),
                    ),
                    (
                        ciborium::Value::Text("p".into()),
                        ciborium::Value::Array(vec![ciborium::Value::Map(vec![
                            (
                                ciborium::Value::Text("a".into()),
                                ciborium::Value::Integer(4.into()),
                            ),
                            (
                                ciborium::Value::Text("s".into()),
                                ciborium::Value::Text("deadbeef".into()),
                            ),
                            (
                                ciborium::Value::Text("c".into()),
                                ciborium::Value::Bytes(hex::decode(&proof.c).unwrap()),
                            ),
                        ])]),
                    ),
                ])]),
            ),
        ]);
        let mut buf = Vec::new();
        ciborium::into_writer(&cbor_val, &mut buf).unwrap();
        let token_b = format!("cashuB{}", URL_SAFE_NO_PAD.encode(buf));
        let dec_b = decode_cashu_token(&token_b).unwrap();
        assert_eq!(dec_b.mint_url, "https://mint.example.com");
        assert_eq!(dec_b.proofs[0].id, "00ad268c4d1f5826");
        assert_eq!(dec_b.proofs[0].c, proof.c);
    }

    #[test]
    fn reclaim_store_persists_and_prunes() {
        let dir = tempfile::tempdir().unwrap();
        let store = FileReclaimStore::in_data_dir(dir.path());
        let rec = SpilmanReclaimRecord {
            channel_id: "ch1".into(),
            mint_url: "https://mint.example.com".into(),
            unit: "sat".into(),
            keyset_id: "00ad268c4d1f5826".into(),
            input_fee_ppk: 0,
            capacity: 8,
            funding_token_amount: 8,
            setup_timestamp: 1000,
            expiry_timestamp: 2000,
            sender_secret_hex: "11".repeat(32),
            sender_pubkey_hex: "02".to_string() + &"22".repeat(32),
            receiver_pubkey_hex: "02".to_string() + &"33".repeat(32),
            output_version: 2,
            last_paid_sat: 2,
            closed_at: Some(1500),
            funding_proofs: vec![],
            ..SpilmanReclaimRecord::default()
        };
        store.upsert(rec.clone()).unwrap();
        assert_eq!(store.load().unwrap().len(), 1);
        store.remove("ch1").unwrap();
        assert!(store.load().unwrap().is_empty());
    }

    #[test]
    fn unblind_proofs_attaches_blinding_factor_r_to_dleq() {
        let secp = Secp256k1::new();
        let mint_sk = SecretKey::from_slice(&[7u8; 32]).unwrap();
        let mint_pk = PublicKey::from_secret_key(&secp, &mint_sk);
        let r = SecretKey::from_slice(&[9u8; 32]).unwrap();
        let secret = "test-secret".to_string();
        let b_blind = blind_message(secret.as_bytes(), &r).unwrap();
        let b_pt = parse_pubkey(&b_blind).unwrap();
        let c_blind = b_pt.mul_tweak(&secp, &Scalar::from(mint_sk)).unwrap();

        let mut keys = BTreeMap::new();
        keys.insert(4, hex::encode(mint_pk.serialize()));
        let ks = MintKeysetInfo {
            mint_url: "https://mint.example.com".into(),
            keyset_id: "00ad268c4d1f5826".into(),
            unit: "sat".into(),
            input_fee_ppk: 0,
            keys,
            amounts_desc: vec![4],
            all_keysets: HashMap::new(),
        };
        let items = vec![(
            secret,
            r,
            BlindedMessage {
                amount: 4,
                id: ks.keyset_id.clone(),
                b_blind,
            },
        )];
        let sigs = vec![BlindSignature {
            amount: 4,
            id: ks.keyset_id.clone(),
            c_blind: hex::encode(c_blind.serialize()),
            dleq: Some(CashuDleq {
                e: "aa".repeat(32),
                r: None,
                s: "bb".repeat(32),
            }),
        }];
        let proofs = unblind_proofs(&items, &sigs, &ks).unwrap();
        assert_eq!(proofs.len(), 1);
        let dleq = proofs[0].dleq.as_ref().expect("dleq preserved");
        assert_eq!(
            dleq.r.as_deref(),
            Some(hex::encode(r.secret_bytes()).as_str())
        );

        let canonical = proofs[0].to_canonical_json();
        assert_eq!(
            canonical["dleq"]["r"].as_str(),
            Some(hex::encode(r.secret_bytes()).as_str())
        );

        // A proof with missing `r` must not emit an invalid partial `dleq` object.
        let mut partial = proofs[0].clone();
        partial.dleq.as_mut().unwrap().r = None;
        assert!(partial.to_canonical_json().get("dleq").is_none());
    }

    #[test]
    fn nostr_vpn_collection_deadline_renewal_sizing_and_offline_restore_match_ts() {
        let start = 1_000_000_u64;
        let hour = 3_600_u64;
        assert_eq!(paid_route_collection_after_secs(24 * hour), 12 * hour);
        assert_eq!(paid_route_collection_after_secs(48 * hour), 12 * hour);
        assert_eq!(paid_route_collection_after_secs(hour), hour / 2);
        assert_eq!(paid_route_collection_after_secs(1), 0);
        assert_eq!(
            channel_routing_expires_at_unix(start, start + 24 * hour),
            start + 12 * hour
        );

        let cutoff = start + 12 * hour;
        // 10 sat @ 20 sat/GB = 500 MB capacity -> renews at 50% (250 MB) or 60s before cutoff.
        assert!(!channel_needs_renewal(
            start,
            start + 24 * hour,
            10,
            20_000,
            0,
            0,
            start + 10
        ));
        assert!(!channel_needs_renewal(
            start,
            start + 24 * hour,
            10,
            20_000,
            0,
            200_000_000,
            start + 10
        ));
        assert!(channel_needs_renewal(
            start,
            start + 24 * hour,
            10,
            20_000,
            0,
            250_000_000,
            start + 10
        ));
        assert!(!channel_needs_renewal(
            start,
            start + 24 * hour,
            10,
            20_000,
            0,
            0,
            cutoff - 61
        ));
        assert!(channel_needs_renewal(
            start,
            start + 24 * hour,
            10,
            20_000,
            0,
            0,
            cutoff - 60
        ));

        assert!(!offer_terms_worsened(
            20_000, 0, 262_144, 20_000, 86_400, 0, 262_144
        ));
        assert!(offer_terms_worsened(
            20_000, 0, 262_144, 25_000, 86_400, 0, 262_144
        ));
        assert!(offer_terms_worsened(
            20_000, 0, 262_144, 20_000, 120, 0, 262_144
        ));

        // Cold-start & steady-state sizing vectors shared with TS:
        assert_eq!(
            recommended_channel_capacity_sat(100_000, 1_000, 86_400, 0, 0, None, 100),
            11
        );
        assert_eq!(
            recommended_channel_capacity_sat(20_000, 1_000, 86_400, 0, 0, None, 100),
            3
        );
        assert_eq!(
            recommended_channel_capacity_sat(20_000, 1_000, 86_400, 500_000_000, 600, None, 100),
            60
        );
        assert_eq!(
            recommended_channel_capacity_sat(
                20_000,
                1_000,
                86_400,
                500_000_000,
                600,
                Some(25),
                100
            ),
            25
        );

        // Deterministic cross-language Spilman v2 vector (sk=1, receiver=2*G) for Rust <-> TS parity.
        let secp = Secp256k1::new();
        let sender_sk = SecretKey::from_slice(&[
            0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            0, 0, 1,
        ])
        .unwrap();
        let recv_sk = SecretKey::from_slice(&[
            0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            0, 0, 2,
        ])
        .unwrap();
        let sender_pk = hex::encode(PublicKey::from_secret_key(&secp, &sender_sk).serialize());
        let recv_pk = hex::encode(PublicKey::from_secret_key(&secp, &recv_sk).serialize());
        let sender_sk_hex = hex::encode(sender_sk.secret_bytes());
        let secret = compute_channel_secret_hex(&sender_sk_hex, &recv_pk).unwrap();
        assert_eq!(
            secret, "1f5ebc03195cd09bb7595e34cac1f67d5569f6d6c565663879462a5e8580cd24",
            "Spilman channel_secret_hex must match TypeScript @hashtree/nvpn-exit bit-for-bit"
        );
        let params = SpilmanChannelParams {
            mint: "https://mint.example".into(),
            unit: "sat".into(),
            capacity: 16,
            funding_token_amount: 16,
            keyset_id: "009a1f293253e41e".into(),
            input_fee_ppk: 0,
            maximum_amount: 64,
            setup_timestamp: 1_700_000_000,
            sender_pubkey: sender_pk.clone(),
            receiver_pubkey: recv_pk.clone(),
            expiry_timestamp: 1_700_086_400,
            output_version: 2,
        };
        let channel_id = params.channel_id(&secret);
        assert_eq!(
            channel_id, "ed24eaff139c71698ff4dae8021833c7cbad3d582ffc6c5583ffd3a0bcdf1474",
            "Spilman v2 channel_id must match TypeScript @hashtree/nvpn-exit bit-for-bit"
        );
        let rec = SpilmanReclaimRecord {
            channel_id: channel_id.clone(),
            mint_url: "https://mint.example".into(),
            unit: "sat".into(),
            keyset_id: "009a1f293253e41e".into(),
            input_fee_ppk: 0,
            capacity: 16,
            funding_token_amount: 16,
            setup_timestamp: 1_700_000_000,
            expiry_timestamp: 1_700_086_400,
            sender_secret_hex: sender_sk_hex,
            sender_pubkey_hex: sender_pk.clone(),
            receiver_pubkey_hex: recv_pk,
            output_version: 2,
            last_paid_sat: 1,
            closed_at: None,
            funding_proofs: vec![CashuProof {
                amount: 16,
                id: "009a1f293253e41e".into(),
                secret: "[\"P2PK\",{\"nonce\":\"deadbeef\",\"data\":\"0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798\"}]".into(),
                c: sender_pk,
                witness: None,
                dleq: None,
            }],
            maximum_amount: Some(64),
            keyset_amounts_desc: vec![64, 32, 16, 8, 4, 2, 1],
            ..SpilmanReclaimRecord::default()
        };
        let restored = restore_spilman_channel(&rec).unwrap();
        assert_eq!(restored.channel_id, channel_id);
        let signed = restored.sign_commitment(5).unwrap();
        assert_eq!(signed.channel_id, channel_id);
        assert!(signed.signature.starts_with("sigall-compat-v1:"));
    }
}
