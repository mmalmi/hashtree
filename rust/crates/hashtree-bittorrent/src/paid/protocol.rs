//! Inner `ht_pay` messages exchanged inside [`crate::paid::channel::ProtectedChannel`].
//!
//! Payment messages (`Request::Get`, `Request::Pay`, `Reply::Quote`, `Reply::Paid`,
//! `Reply::Error`, `Reply::NoResult`) travel verbatim as canonical bytes from
//! `hashtree-paid-retrieval` with no changes to the common wire format.

use std::collections::BTreeMap;

use hashtree_paid_retrieval::{
    bencode::{self, Value},
    ContentHash, MAX_HEADER_BYTES,
};

use crate::{Error, Result};

const MAX_PROOF_SIBLINGS: usize = 31;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InnerRequest {
    /// Carries an encoded `hashtree_paid_retrieval::Request::Pay`.
    Pay { id: u64, payload: Vec<u8> },
    /// Requests gate authorization for a specific piece (v1) or leaf block (v2),
    /// carrying an encoded `hashtree_paid_retrieval::Request::Get`.
    Auth {
        id: u64,
        piece: u32,
        offset: u32,
        len: u32,
        payload: Vec<u8>,
    },
    /// Requests the BEP 52 leaf hash + Merkle proof for a v2 16 KiB block
    /// before any payment is authorized.
    V2Proof {
        id: u64,
        piece: u32,
        offset: u32,
        len: u32,
    },
}

impl InnerRequest {
    pub fn id(&self) -> u64 {
        match self {
            Self::Pay { id, .. } | Self::Auth { id, .. } | Self::V2Proof { id, .. } => *id,
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut dict = BTreeMap::new();
        match self {
            Self::Pay { id, payload } => {
                put_uint(&mut dict, "id", *id);
                put_text(&mut dict, "m", "pay");
                put_bytes(&mut dict, "p", payload);
            }
            Self::Auth {
                id,
                piece,
                offset,
                len,
                payload,
            } => {
                put_uint(&mut dict, "id", *id);
                put_uint(&mut dict, "len", u64::from(*len));
                put_text(&mut dict, "m", "auth");
                put_uint(&mut dict, "off", u64::from(*offset));
                put_bytes(&mut dict, "p", payload);
                put_uint(&mut dict, "pi", u64::from(*piece));
            }
            Self::V2Proof {
                id,
                piece,
                offset,
                len,
            } => {
                put_uint(&mut dict, "id", *id);
                put_uint(&mut dict, "len", u64::from(*len));
                put_text(&mut dict, "m", "v2_proof");
                put_uint(&mut dict, "off", u64::from(*offset));
                put_uint(&mut dict, "pi", u64::from(*piece));
            }
        }
        let mut out = Vec::new();
        bencode::encode(&Value::Dict(dict), &mut out);
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        let dict = parse_dict(bytes)?;
        let id = get_uint(&dict, "id")?;
        match get_text(&dict, "m")?.as_str() {
            "pay" => Ok(Self::Pay {
                id,
                payload: get_bytes(&dict, "p", MAX_HEADER_BYTES)?,
            }),
            "auth" => Ok(Self::Auth {
                id,
                piece: get_u32(&dict, "pi")?,
                offset: get_u32(&dict, "off")?,
                len: get_u32(&dict, "len")?,
                payload: get_bytes(&dict, "p", MAX_HEADER_BYTES)?,
            }),
            "v2_proof" => Ok(Self::V2Proof {
                id,
                piece: get_u32(&dict, "pi")?,
                offset: get_u32(&dict, "off")?,
                len: get_u32(&dict, "len")?,
            }),
            _ => Err(Error::Engine("unknown ht_pay inner request".into())),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InnerReply {
    /// Carries an encoded `hashtree_paid_retrieval::Reply` (`Quote`, `Paid`, `Error`, `NoResult`).
    Payment { id: u64, payload: Vec<u8> },
    /// Gate authorization granted; native `request`/`piece` for `(piece, offset, len)` is now open.
    Allow {
        id: u64,
        piece: u32,
        offset: u32,
        len: u32,
        hash: ContentHash,
        charged_msat: u64,
        balance_msat: i64,
        duplicate: bool,
    },
    /// BEP 52 leaf hash + sibling proof up to the file's trusted `pieces root`.
    Proof {
        id: u64,
        file_index: u32,
        block_index: u64,
        leaf_hash: [u8; 32],
        siblings: Vec<[u8; 32]>,
    },
}

impl InnerReply {
    pub fn id(&self) -> u64 {
        match self {
            Self::Payment { id, .. } | Self::Allow { id, .. } | Self::Proof { id, .. } => *id,
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut dict = BTreeMap::new();
        match self {
            Self::Payment { id, payload } => {
                put_uint(&mut dict, "id", *id);
                put_text(&mut dict, "m", "reply");
                put_bytes(&mut dict, "p", payload);
            }
            Self::Allow {
                id,
                piece,
                offset,
                len,
                hash,
                charged_msat,
                balance_msat,
                duplicate,
            } => {
                put_int(&mut dict, "b", *balance_msat);
                put_uint(&mut dict, "c", *charged_msat);
                if *duplicate {
                    put_uint(&mut dict, "d", 1);
                }
                put_bytes(&mut dict, "h", hash.digest());
                put_uint(&mut dict, "id", *id);
                put_uint(&mut dict, "len", u64::from(*len));
                put_text(&mut dict, "m", "allow");
                put_uint(&mut dict, "off", u64::from(*offset));
                put_uint(&mut dict, "pi", u64::from(*piece));
                if matches!(hash, ContentHash::Sha1(_)) {
                    put_text(&mut dict, "y", "sha1");
                }
            }
            Self::Proof {
                id,
                file_index,
                block_index,
                leaf_hash,
                siblings,
            } => {
                put_uint(&mut dict, "bi", *block_index);
                put_uint(&mut dict, "fi", u64::from(*file_index));
                put_bytes(&mut dict, "h", leaf_hash);
                put_uint(&mut dict, "id", *id);
                put_text(&mut dict, "m", "proof");
                let mut flat = Vec::with_capacity(siblings.len() * 32);
                for sib in siblings {
                    flat.extend_from_slice(sib);
                }
                put_bytes(&mut dict, "s", &flat);
            }
        }
        let mut out = Vec::new();
        bencode::encode(&Value::Dict(dict), &mut out);
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        let dict = parse_dict(bytes)?;
        let id = get_uint(&dict, "id")?;
        match get_text(&dict, "m")?.as_str() {
            "reply" => Ok(Self::Payment {
                id,
                payload: get_bytes(&dict, "p", MAX_HEADER_BYTES)?,
            }),
            "allow" => {
                let hash = match dict.get(&b"y"[..]) {
                    None => ContentHash::Sha256(get_fixed(&dict, "h")?),
                    Some(v) => match v.as_bytes().and_then(|b| std::str::from_utf8(b).ok()) {
                        Some("sha1") => ContentHash::Sha1(get_fixed(&dict, "h")?),
                        _ => return Err(Error::Engine("unsupported ht_pay hash algorithm".into())),
                    },
                };
                let duplicate = match dict.get(&b"d"[..]) {
                    None => false,
                    Some(_) => get_uint(&dict, "d")? != 0,
                };
                Ok(Self::Allow {
                    id,
                    piece: get_u32(&dict, "pi")?,
                    offset: get_u32(&dict, "off")?,
                    len: get_u32(&dict, "len")?,
                    hash,
                    charged_msat: get_uint(&dict, "c")?,
                    balance_msat: get_int(&dict, "b")?,
                    duplicate,
                })
            }
            "proof" => {
                let raw_siblings = get_bytes(&dict, "s", MAX_PROOF_SIBLINGS * 32)?;
                if raw_siblings.len() % 32 != 0 {
                    return Err(Error::Engine(
                        "invalid ht_pay v2 proof sibling alignment".into(),
                    ));
                }
                let siblings = raw_siblings
                    .chunks_exact(32)
                    .map(|c| c.try_into().unwrap())
                    .collect();
                Ok(Self::Proof {
                    id,
                    file_index: get_u32(&dict, "fi")?,
                    block_index: get_uint(&dict, "bi")?,
                    leaf_hash: get_fixed(&dict, "h")?,
                    siblings,
                })
            }
            _ => Err(Error::Engine("unknown ht_pay inner reply".into())),
        }
    }
}

fn put_uint(dict: &mut BTreeMap<Vec<u8>, Value>, key: &str, value: u64) {
    dict.insert(
        key.as_bytes().to_vec(),
        Value::Int(i64::try_from(value).unwrap_or(i64::MAX)),
    );
}

fn put_int(dict: &mut BTreeMap<Vec<u8>, Value>, key: &str, value: i64) {
    dict.insert(key.as_bytes().to_vec(), Value::Int(value));
}

fn put_bytes(dict: &mut BTreeMap<Vec<u8>, Value>, key: &str, value: &[u8]) {
    dict.insert(key.as_bytes().to_vec(), Value::Bytes(value.to_vec()));
}

fn put_text(dict: &mut BTreeMap<Vec<u8>, Value>, key: &str, value: &str) {
    put_bytes(dict, key, value.as_bytes());
}

fn parse_dict(bytes: &[u8]) -> Result<BTreeMap<Vec<u8>, Value>> {
    let (value, used) = bencode::decode_prefix(bytes)
        .map_err(|_| Error::Engine("ht_pay message is not canonical bencode".into()))?;
    if used != bytes.len() {
        return Err(Error::Engine("ht_pay message has trailing bytes".into()));
    }
    match value {
        Value::Dict(dict) => Ok(dict),
        _ => Err(Error::Engine("ht_pay message is not a dictionary".into())),
    }
}

fn get_int(dict: &BTreeMap<Vec<u8>, Value>, key: &str) -> Result<i64> {
    dict.get(key.as_bytes())
        .and_then(Value::as_int)
        .ok_or_else(|| Error::Engine(format!("ht_pay missing or invalid integer '{key}'")))
}

fn get_uint(dict: &BTreeMap<Vec<u8>, Value>, key: &str) -> Result<u64> {
    u64::try_from(get_int(dict, key)?)
        .map_err(|_| Error::Engine(format!("ht_pay negative integer '{key}'")))
}

fn get_u32(dict: &BTreeMap<Vec<u8>, Value>, key: &str) -> Result<u32> {
    u32::try_from(get_uint(dict, key)?)
        .map_err(|_| Error::Engine(format!("ht_pay integer out of u32 range '{key}'")))
}

fn get_bytes(dict: &BTreeMap<Vec<u8>, Value>, key: &str, max: usize) -> Result<Vec<u8>> {
    dict.get(key.as_bytes())
        .and_then(Value::as_bytes)
        .filter(|b| b.len() <= max)
        .map(|b| b.to_vec())
        .ok_or_else(|| Error::Engine(format!("ht_pay missing or oversized bytes '{key}'")))
}

fn get_fixed<const N: usize>(dict: &BTreeMap<Vec<u8>, Value>, key: &str) -> Result<[u8; N]> {
    dict.get(key.as_bytes())
        .and_then(Value::as_bytes)
        .and_then(|b| b.try_into().ok())
        .ok_or_else(|| Error::Engine(format!("ht_pay invalid fixed field '{key}'")))
}

fn get_text(dict: &BTreeMap<Vec<u8>, Value>, key: &str) -> Result<String> {
    dict.get(key.as_bytes())
        .and_then(Value::as_bytes)
        .filter(|b| b.len() <= 64)
        .and_then(|b| std::str::from_utf8(b).ok())
        .map(str::to_owned)
        .ok_or_else(|| Error::Engine(format!("ht_pay missing or invalid text '{key}'")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use hashtree_paid_retrieval::{Payment, Reply, Request, METHOD_CASHU};

    #[test]
    fn inner_messages_round_trip_with_unmodified_payment_wire() {
        let pay = Request::Pay {
            account: Some([1u8; 32]),
            payment: Payment {
                id: [2u8; 16],
                method: METHOD_CASHU.into(),
                mint: "https://mint.test".into(),
                token: "cashuAtoken".into(),
            },
        };
        let req = InnerRequest::Pay {
            id: 7,
            payload: pay.encode(),
        };
        let decoded = InnerRequest::decode(&req.encode()).unwrap();
        assert_eq!(decoded, req);
        let InnerRequest::Pay { payload, .. } = decoded else {
            panic!("expected pay");
        };
        assert_eq!(Request::decode(&payload).unwrap(), pay);

        let auth = InnerRequest::Auth {
            id: 9,
            piece: 3,
            offset: 0,
            len: 32768,
            payload: Request::Get {
                hash: ContentHash::Sha1([4u8; 20]),
                account: Some([1u8; 32]),
                max_msat: 500,
                htl: 0,
                payment: None,
            }
            .encode(),
        };
        assert_eq!(InnerRequest::decode(&auth.encode()).unwrap(), auth);

        let v2_proof = InnerRequest::V2Proof {
            id: 11,
            piece: 2,
            offset: 16384,
            len: 16384,
        };
        assert_eq!(InnerRequest::decode(&v2_proof.encode()).unwrap(), v2_proof);

        let allow = InnerReply::Allow {
            id: 9,
            piece: 3,
            offset: 0,
            len: 32768,
            hash: ContentHash::Sha1([4u8; 20]),
            charged_msat: 10,
            balance_msat: 990,
            duplicate: true,
        };
        assert_eq!(InnerReply::decode(&allow.encode()).unwrap(), allow);

        let paid = Reply::Paid {
            payment: [2u8; 16],
            credited_msat: 1000,
            balance_msat: 1000,
        };
        let wrapped = InnerReply::Payment {
            id: 7,
            payload: paid.encode(),
        };
        assert_eq!(InnerReply::decode(&wrapped.encode()).unwrap(), wrapped);

        let proof = InnerReply::Proof {
            id: 11,
            file_index: 1,
            block_index: 5,
            leaf_hash: [9u8; 32],
            siblings: vec![[10u8; 32], [11u8; 32]],
        };
        assert_eq!(InnerReply::decode(&proof.encode()).unwrap(), proof);
    }
}
