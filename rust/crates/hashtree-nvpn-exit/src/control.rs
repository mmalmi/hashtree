//! `NVPN-FIPS-CTRL` wire framing and JSON control records matching `nostr-vpn-core`.
//!
//! CRITICAL INVARIANT: `paid_route_payment.id` is `hex(SHA256(serde_json::to_vec(&envelope)))`.
//! Every struct below preserves the exact Rust field declaration order expected by `nostr-vpn`
//! sellers, and `params` / `funding_proofs` serialize with sorted BTreeMap keys.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{ExitError, Result};

/// Service port for reliable stateful `NVPN-FIPS-CTRL` frames over `FipsTcpEndpoint`.
pub const FIPS_STATE_CONTROL_PORT: u16 = 7_370;
/// Maximum encoded `NVPN-FIPS-CTRL` record size (128 KiB).
pub const FIPS_STATE_CONTROL_MAX_RECORD_BYTES: usize = 128 * 1024;
/// ASCII magic prefix + NUL byte (`"NVPN-FIPS-CTRL\0"`).
pub const CTRL_MAGIC: &[u8] = b"NVPN-FIPS-CTRL\0";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WireControlEnvelope {
    pub v: u32,
    pub frame: ControlFrame,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ControlFrame {
    Ping {
        network_id: String,
        sent_at: u64,
    },
    Pong {
        network_id: String,
        sent_at: u64,
        replied_at: u64,
    },
    PaidRoutePayment {
        id: String,
        envelope: PaidRoutePaymentEnvelope,
    },
    PaidRoutePaymentAck {
        id: String,
    },
    PaidRouteSessionOpen {
        open: PaidRouteSessionOpen,
    },
    PaidRouteSessionOpenAck {
        lease_id: String,
    },
}

/// Exact field order matching `nostr-vpn-core`:
/// `version, service_id, lease_id, buyer, seller, sent_at_unix, payload`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PaidRoutePaymentEnvelope {
    pub version: u32,
    pub service_id: String,
    pub lease_id: String,
    pub buyer: String,
    pub seller: String,
    pub sent_at_unix: u64,
    pub payload: PaidRoutePaymentPayload,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PaidRoutePaymentPayload {
    ChannelOpen {
        mint_url: String,
        unit: String,
        capacity: u64,
        expires_unix: u64,
        receiver_pubkey_hex: String,
        paid_msat: u64,
        payment: SpilmanPaymentProof,
    },
    BalanceUpdate {
        delivered_units: u64,
        amount_due_msat: u64,
        paid_msat: u64,
        payment: SpilmanPaymentProof,
    },
    CooperativeClose {
        final_paid_msat: u64,
        payment: SpilmanPaymentProof,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpilmanPaymentProof {
    pub channel_id: String,
    pub balance: u64,
    pub signature: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub params: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub funding_proofs: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PaidRouteSessionOpen {
    pub version: String,
    pub service_id: String,
    pub lease_id: String,
    pub channel_id: String,
    pub seller_npub: String,
    pub buyer_tunnel_ip: String,
    pub expires_at_unix: u64,
}

/// Compute the deterministic SHA-256 hex ID of a payment envelope matching `nostr-vpn`.
pub fn payment_envelope_id(envelope: &PaidRoutePaymentEnvelope) -> Result<String> {
    let encoded = serde_json::to_vec(envelope)
        .map_err(|e| ExitError::Control(format!("failed to serialize payment envelope: {e}")))?;
    Ok(hex::encode(Sha256::digest(&encoded)))
}

/// Encode a `ControlFrame` with the `NVPN-FIPS-CTRL\0` prefix.
pub fn encode_control_frame(frame: &ControlFrame) -> Result<Vec<u8>> {
    let wire = WireControlEnvelope {
        v: 1,
        frame: frame.clone(),
    };
    let json = serde_json::to_vec(&wire)
        .map_err(|e| ExitError::Control(format!("failed to encode control frame: {e}")))?;
    let total = CTRL_MAGIC.len() + json.len();
    if total > FIPS_STATE_CONTROL_MAX_RECORD_BYTES {
        return Err(ExitError::Control(format!(
            "control frame exceeds {} byte limit ({total})",
            FIPS_STATE_CONTROL_MAX_RECORD_BYTES
        )));
    }
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(CTRL_MAGIC);
    out.extend_from_slice(&json);
    Ok(out)
}

/// Returns `true` if `bytes` begins with `NVPN-FIPS-CTRL\0`.
pub fn is_control_frame_bytes(bytes: &[u8]) -> bool {
    bytes.starts_with(CTRL_MAGIC)
}

/// Decode a `NVPN-FIPS-CTRL\0` frame; returns `Ok(None)` if incomplete/invalid JSON.
pub fn decode_control_frame(bytes: &[u8]) -> Result<ControlFrame> {
    if !bytes.starts_with(CTRL_MAGIC) {
        return Err(ExitError::Control("missing NVPN-FIPS-CTRL magic".into()));
    }
    if bytes.len() > FIPS_STATE_CONTROL_MAX_RECORD_BYTES {
        return Err(ExitError::Control("control frame exceeds max size".into()));
    }
    let wire: WireControlEnvelope = serde_json::from_slice(&bytes[CTRL_MAGIC.len()..])
        .map_err(|e| ExitError::Control(format!("invalid control JSON: {e}")))?;
    if wire.v != 1 {
        return Err(ExitError::Control(format!(
            "unsupported control version {}",
            wire.v
        )));
    }
    Ok(wire.frame)
}

/// Compute billable millisats matching `nostr-vpn`'s integer `div_ceil`:
/// `ceil(max(0, delivered - free_probe_units) * price_msat_per_gb / 1_000_000_000)`.
pub fn price_due_msat(delivered_bytes: u64, free_probe_units: u64, price_msat_per_gb: u64) -> u64 {
    let billable = delivered_bytes.saturating_sub(free_probe_units);
    if billable == 0 || price_msat_per_gb == 0 {
        return 0;
    }
    let num = (billable as u128) * (price_msat_per_gb as u128);
    num.div_ceil(1_000_000_000) as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_frame_roundtrip_and_envelope_hash_order() {
        let env = PaidRoutePaymentEnvelope {
            version: 1,
            service_id: "exit-1".into(),
            lease_id: "bt-1700000000-abcd1234".into(),
            buyer: "npub1buyer".into(),
            seller: "npub1seller".into(),
            sent_at_unix: 1_700_000_000,
            payload: PaidRoutePaymentPayload::BalanceUpdate {
                delivered_units: 2_000_000,
                amount_due_msat: 1000,
                paid_msat: 2000,
                payment: SpilmanPaymentProof {
                    channel_id: "aa".repeat(32),
                    balance: 2,
                    signature: "sigall-compat-v1:11:22".into(),
                    params: None,
                    funding_proofs: None,
                },
            },
        };
        let encoded_env = serde_json::to_string(&env).unwrap();
        assert!(encoded_env.starts_with(
            r#"{"version":1,"service_id":"exit-1","lease_id":"bt-1700000000-abcd1234","buyer":"npub1buyer","seller":"npub1seller","sent_at_unix":1700000000,"payload":{"type":"balance_update","delivered_units":2000000,"amount_due_msat":1000,"paid_msat":2000,"payment":{"channel_id":"#
        ));

        let id = payment_envelope_id(&env).unwrap();
        assert_eq!(id.len(), 64);

        let frame = ControlFrame::PaidRoutePayment {
            id: id.clone(),
            envelope: env,
        };
        let wire = encode_control_frame(&frame).unwrap();
        assert!(is_control_frame_bytes(&wire));
        match decode_control_frame(&wire).unwrap() {
            ControlFrame::PaidRoutePayment { id: dec_id, .. } => assert_eq!(dec_id, id),
            other => panic!("unexpected frame: {other:?}"),
        }
    }

    #[test]
    fn price_due_matches_ceiling_math() {
        assert_eq!(price_due_msat(500_000, 1_048_576, 10_000), 0);
        assert_eq!(price_due_msat(1_048_577, 1_048_576, 10_000), 1);
        assert_eq!(price_due_msat(1_000_000_000, 0, 10_000), 10_000);
        assert_eq!(price_due_msat(1_000_000_001, 0, 10_000), 10_001);
    }
}
