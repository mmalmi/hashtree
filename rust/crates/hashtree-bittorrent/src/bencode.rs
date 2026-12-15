//! Strict canonical bencode codec for BitTorrent `.torrent` files, BEP 9 `ut_metadata`,
//! BEP 10 extended messages, BEP 5 DHT KRPC, and HTTP tracker responses.

use std::collections::BTreeMap;

use crate::{Error, Result};

pub const MAX_BENCODE_DEPTH: usize = 64;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BencodeValue {
    Int(i64),
    Bytes(Vec<u8>),
    List(Vec<BencodeValue>),
    Dict(BTreeMap<Vec<u8>, BencodeValue>),
}

impl BencodeValue {
    pub fn as_int(&self) -> Option<i64> {
        match self {
            Self::Int(v) => Some(*v),
            _ => None,
        }
    }

    pub fn as_u64(&self) -> Option<u64> {
        self.as_int().and_then(|v| u64::try_from(v).ok())
    }

    pub fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            Self::Bytes(v) => Some(v),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<String> {
        self.as_bytes()
            .map(|b| String::from_utf8_lossy(b).into_owned())
    }

    pub fn as_list(&self) -> Option<&[BencodeValue]> {
        match self {
            Self::List(v) => Some(v),
            _ => None,
        }
    }

    pub fn as_dict(&self) -> Option<&BTreeMap<Vec<u8>, BencodeValue>> {
        match self {
            Self::Dict(v) => Some(v),
            _ => None,
        }
    }

    pub fn dict_get(&self, key: &[u8]) -> Option<&BencodeValue> {
        self.as_dict()?.get(key)
    }
}

pub fn encode(value: &BencodeValue) -> Vec<u8> {
    let mut out = Vec::new();
    encode_into(value, &mut out);
    out
}

pub fn encode_into(value: &BencodeValue, out: &mut Vec<u8>) {
    match value {
        BencodeValue::Int(n) => {
            out.push(b'i');
            out.extend_from_slice(n.to_string().as_bytes());
            out.push(b'e');
        }
        BencodeValue::Bytes(bytes) => {
            out.extend_from_slice(bytes.len().to_string().as_bytes());
            out.push(b':');
            out.extend_from_slice(bytes);
        }
        BencodeValue::List(items) => {
            out.push(b'l');
            for item in items {
                encode_into(item, out);
            }
            out.push(b'e');
        }
        BencodeValue::Dict(map) => {
            out.push(b'd');
            // BTreeMap<Vec<u8>, _> iterates in strict lexicographical raw-byte order per BEP 3.
            for (k, v) in map {
                out.extend_from_slice(k.len().to_string().as_bytes());
                out.push(b':');
                out.extend_from_slice(k);
                encode_into(v, out);
            }
            out.push(b'e');
        }
    }
}

/// Decode one complete bencode value, rejecting trailing garbage.
pub fn decode(input: &[u8]) -> Result<BencodeValue> {
    let (val, consumed, _) = decode_prefix_inner(input, false)?;
    if consumed != input.len() {
        return Err(Error::Invalid("trailing bytes after bencode value".into()));
    }
    Ok(val)
}

/// Decode one bencode value from the start of `input`, returning `(value, next_offset)`.
/// Used by BEP 9 `ut_metadata` where raw metadata bytes immediately follow the bencoded dict.
pub fn decode_prefix(input: &[u8]) -> Result<(BencodeValue, usize)> {
    let (val, next, _) = decode_prefix_inner(input, false)?;
    Ok((val, next))
}

/// Decode a `.torrent` root dictionary while capturing the exact raw byte range of its top-level
/// `"info"` value so v1 SHA-1 / v2 SHA-256 infohashes are computed over unmodified wire bytes.
pub fn decode_with_info_range(input: &[u8]) -> Result<(BencodeValue, Option<(usize, usize)>)> {
    let (val, consumed, info_range) = decode_prefix_inner(input, true)?;
    if consumed != input.len() {
        return Err(Error::Invalid("trailing bytes after .torrent root".into()));
    }
    Ok((val, info_range))
}

fn decode_prefix_inner(
    input: &[u8],
    capture_info: bool,
) -> Result<(BencodeValue, usize, Option<(usize, usize)>)> {
    let mut parser = Parser {
        input,
        pos: 0,
        info_range: None,
    };
    let val = parser.parse_value(0, capture_info)?;
    Ok((val, parser.pos, parser.info_range))
}

struct Parser<'a> {
    input: &'a [u8],
    pos: usize,
    info_range: Option<(usize, usize)>,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Result<u8> {
        self.input
            .get(self.pos)
            .copied()
            .ok_or_else(|| Error::Invalid("unexpected end of bencode".into()))
    }

    fn parse_value(&mut self, depth: usize, capture_top_info: bool) -> Result<BencodeValue> {
        if depth > MAX_BENCODE_DEPTH {
            return Err(Error::Invalid("bencode nesting exceeds limit".into()));
        }
        match self.peek()? {
            b'i' => self.parse_int(),
            b'l' => self.parse_list(depth),
            b'd' => self.parse_dict(depth, capture_top_info),
            b'0'..=b'9' => Ok(BencodeValue::Bytes(self.parse_bytes()?)),
            other => Err(Error::Invalid(format!(
                "unexpected bencode token byte 0x{other:02x} at offset {}",
                self.pos
            ))),
        }
    }

    fn parse_int(&mut self) -> Result<BencodeValue> {
        self.pos += 1; // skip 'i'
        let start = self.pos;
        let end = self.input[start..]
            .iter()
            .position(|&b| b == b'e')
            .ok_or_else(|| Error::Invalid("unterminated bencode integer".into()))?
            + start;
        let raw = &self.input[start..end];
        if raw.is_empty() {
            return Err(Error::Invalid("empty bencode integer".into()));
        }
        if raw == b"-0"
            || (raw.len() > 1 && raw[0] == b'0')
            || (raw.len() > 2 && raw[0] == b'-' && raw[1] == b'0')
        {
            return Err(Error::Invalid("non-canonical bencode integer".into()));
        }
        let s = std::str::from_utf8(raw)
            .map_err(|_| Error::Invalid("non-UTF8 bencode integer".into()))?;
        let n: i64 = s
            .parse()
            .map_err(|_| Error::Invalid(format!("invalid bencode integer: {s}")))?;
        self.pos = end + 1;
        Ok(BencodeValue::Int(n))
    }

    fn parse_bytes(&mut self) -> Result<Vec<u8>> {
        let start = self.pos;
        let colon = self.input[start..]
            .iter()
            .position(|&b| b == b':')
            .ok_or_else(|| Error::Invalid("unterminated bencode byte string length".into()))?
            + start;
        let len_raw = &self.input[start..colon];
        if len_raw.is_empty() || (len_raw.len() > 1 && len_raw[0] == b'0') {
            return Err(Error::Invalid("non-canonical bencode string length".into()));
        }
        if !len_raw.iter().all(|b| b.is_ascii_digit()) {
            return Err(Error::Invalid("invalid bencode string length".into()));
        }
        let len_str = std::str::from_utf8(len_raw).unwrap();
        let len: usize = len_str
            .parse()
            .map_err(|_| Error::Invalid("bencode string length overflow".into()))?;
        let data_start = colon + 1;
        let data_end = data_start
            .checked_add(len)
            .ok_or_else(|| Error::Invalid("bencode byte string overflow".into()))?;
        if data_end > self.input.len() {
            return Err(Error::Invalid("truncated bencode byte string".into()));
        }
        self.pos = data_end;
        Ok(self.input[data_start..data_end].to_vec())
    }

    fn parse_list(&mut self, depth: usize) -> Result<BencodeValue> {
        self.pos += 1; // skip 'l'
        let mut items = Vec::new();
        while self.peek()? != b'e' {
            items.push(self.parse_value(depth + 1, false)?);
        }
        self.pos += 1;
        Ok(BencodeValue::List(items))
    }

    fn parse_dict(&mut self, depth: usize, capture_top_info: bool) -> Result<BencodeValue> {
        self.pos += 1; // skip 'd'
        let mut map = BTreeMap::new();
        while self.peek()? != b'e' {
            let key = self.parse_bytes()?;
            let val_start = self.pos;
            let val = self.parse_value(depth + 1, false)?;
            let val_end = self.pos;
            if capture_top_info && depth == 0 && key.as_slice() == b"info" {
                self.info_range = Some((val_start, val_end));
            }
            map.insert(key, val);
        }
        self.pos += 1;
        Ok(BencodeValue::Dict(map))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips_canonical_bencode_and_captures_info_range() {
        let mut info = BTreeMap::new();
        info.insert(b"length".to_vec(), BencodeValue::Int(42));
        info.insert(b"name".to_vec(), BencodeValue::Bytes(b"demo.bin".to_vec()));
        let mut root = BTreeMap::new();
        root.insert(
            b"announce".to_vec(),
            BencodeValue::Bytes(b"http://t.example/a".to_vec()),
        );
        root.insert(b"info".to_vec(), BencodeValue::Dict(info.clone()));

        let bytes = encode(&BencodeValue::Dict(root.clone()));
        let (decoded, range) = decode_with_info_range(&bytes).unwrap();
        assert_eq!(decoded, BencodeValue::Dict(root));
        let (start, end) = range.expect("info range");
        assert_eq!(
            &bytes[start..end],
            encode(&BencodeValue::Dict(info)).as_slice()
        );
    }

    #[test]
    fn rejects_non_canonical_ints_and_decodes_prefix() {
        assert!(decode(b"i-0e").is_err());
        assert!(decode(b"i01e").is_err());
        let (v, next) = decode_prefix(b"d4:spami1eeRAWBYTES").unwrap();
        assert_eq!(v.dict_get(b"spam").and_then(BencodeValue::as_int), Some(1));
        assert_eq!(&b"d4:spami1eeRAWBYTES"[next..], b"RAWBYTES");
    }
}
