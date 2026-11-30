//! Adapters for the existing `cashu_service::CashuPaymentClient`, which the
//! `htree-cashu` helper implements.

use async_trait::async_trait;
use cashu_service::CashuPaymentClient;

use crate::seller::{normalize_mint, PaymentReceiver, ReceiveError};
use crate::wallet::{PaymentRequest, RetrievalWallet, WalletError, WalletPayment};

fn failed(error: impl std::fmt::Display) -> WalletError {
    WalletError::Failed(error.to_string())
}

/// Pays providers from a Cashu wallet, using only the mints it was given.
///
/// `CashuPaymentClient` takes no payment id and reports its fee only after
/// the token exists, so this wallet cannot find a payment again after a crash
/// (`recover` returns nothing; the token stays in the wallet's own pending
/// operations) and cannot refuse a fee above `max_fee_sat` in advance.
pub struct CashuWallet<C> {
    client: C,
    mints: Vec<String>,
}

impl<C> CashuWallet<C> {
    /// `mints` are the mints this wallet trusts, in order of preference.
    pub fn new(client: C, mints: Vec<String>) -> Self {
        Self { client, mints }
    }
}

#[async_trait]
impl<C: CashuPaymentClient> RetrievalWallet for CashuWallet<C> {
    async fn pay(&self, request: &PaymentRequest) -> Result<WalletPayment, WalletError> {
        let accepted = |own: &&String| {
            let wanted = request.mints.iter();
            wanted
                .map(|mint| normalize_mint(mint))
                .any(|mint| mint == normalize_mint(own))
        };
        let mut trusted = false;
        for mint in self.mints.iter().filter(accepted) {
            trusted = true;
            let balance = self.client.mint_balance(mint).await.map_err(failed)?;
            let needed_sat = request.amount_sat.saturating_add(request.max_fee_sat);
            if balance.balance_sat < needed_sat {
                continue;
            }
            let sent = self
                .client
                .send_payment(mint, request.amount_sat)
                .await
                .map_err(failed)?;
            return Ok(WalletPayment {
                mint_url: sent.mint_url,
                token: sent.token,
                amount_sat: sent.amount_sat,
                fee_sat: sent.send_fee_sat,
                reclaim_id: Some(sent.operation_id),
            });
        }
        Err(match trusted {
            true => WalletError::InsufficientFunds,
            false => WalletError::NoAcceptedMint,
        })
    }

    async fn balance_sat(&self) -> Result<u64, WalletError> {
        let mut total = 0u64;
        for mint in &self.mints {
            let balance = self.client.mint_balance(mint).await.map_err(failed)?;
            total = total.saturating_add(balance.balance_sat);
        }
        Ok(total)
    }

    async fn reclaim(&self, payment: &WalletPayment) -> Result<(), WalletError> {
        let operation = payment
            .reclaim_id
            .as_deref()
            .ok_or_else(|| failed("payment has no reclaim id"))?;
        self.client
            .revoke_payment(&payment.mint_url, operation)
            .await
            .map_err(failed)
    }
}

/// Redeems client tokens into the provider's Cashu wallet.
///
/// The token's embedded mint URL and unit are validated before invoking the
/// payment client so tokens from unaccepted mints never touch the wallet DB
/// or initiate outbound network requests.
pub struct CashuReceiver<C> {
    client: C,
}

impl<C> CashuReceiver<C> {
    pub fn new(client: C) -> Self {
        Self { client }
    }
}

#[async_trait]
impl<C: CashuPaymentClient> PaymentReceiver for CashuReceiver<C> {
    async fn receive(&self, mint_url: &str, token: &str) -> Result<u64, ReceiveError> {
        validate_cashu_token_mint(token, mint_url)?;
        let received = self
            .client
            .receive_payment(token)
            .await
            .map_err(|_| ReceiveError::Rejected("payment token was rejected".into()))?;
        if received.unit != "sat" || normalize_mint(&received.mint_url) != normalize_mint(mint_url)
        {
            return Err(ReceiveError::Rejected(
                "token belongs to another mint or unit".into(),
            ));
        }
        Ok(received.amount_sat)
    }
}

const MAX_DECODED_TOKEN_BYTES: usize = 64 * 1024;

fn validate_cashu_token_mint(token: &str, expected_mint: &str) -> Result<(), ReceiveError> {
    let token = token.trim();
    let expected = normalize_mint(expected_mint);
    if let Some(payload) = token.strip_prefix("cashuB") {
        let bytes = decode_base64url(payload)
            .ok_or_else(|| ReceiveError::Rejected("malformed cashu token".into()))?;
        let (mint, unit) = parse_cbor_v4_mint_and_unit(&bytes)
            .ok_or_else(|| ReceiveError::Rejected("malformed cashu token".into()))?;
        if normalize_mint(&mint) != expected || unit.as_deref().is_some_and(|u| u != "sat") {
            return Err(ReceiveError::Rejected(
                "token belongs to another mint or unit".into(),
            ));
        }
        return Ok(());
    }
    if let Some(payload) = token.strip_prefix("cashuA") {
        let bytes = decode_base64url(payload)
            .ok_or_else(|| ReceiveError::Rejected("malformed cashu token".into()))?;
        let text = std::str::from_utf8(&bytes)
            .map_err(|_| ReceiveError::Rejected("malformed cashu token".into()))?;
        let (mints, unit) = parse_json_v3_mints_and_unit(text)
            .ok_or_else(|| ReceiveError::Rejected("malformed cashu token".into()))?;
        if mints.is_empty()
            || mints.iter().any(|mint| normalize_mint(mint) != expected)
            || unit.as_deref().is_some_and(|u| u != "sat")
        {
            return Err(ReceiveError::Rejected(
                "token belongs to another mint or unit".into(),
            ));
        }
        return Ok(());
    }
    Err(ReceiveError::Rejected(
        "unsupported cashu token format".into(),
    ))
}

fn decode_base64url(input: &str) -> Option<Vec<u8>> {
    let trimmed = input.trim_end_matches('=');
    if trimmed.is_empty() || trimmed.len() > MAX_DECODED_TOKEN_BYTES * 2 {
        return None;
    }
    let mut out = Vec::with_capacity((trimmed.len() * 3) / 4);
    let mut acc: u32 = 0;
    let mut bits: u8 = 0;
    for byte in trimmed.bytes() {
        let val = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'-' | b'+' => 62,
            b'_' | b'/' => 63,
            _ => return None,
        };
        acc = (acc << 6) | u32::from(val);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            if out.len() > MAX_DECODED_TOKEN_BYTES {
                return None;
            }
        }
    }
    if bits > 0 && (acc & ((1 << bits) - 1)) != 0 {
        return None;
    }
    Some(out)
}

fn parse_cbor_v4_mint_and_unit(bytes: &[u8]) -> Option<(String, Option<String>)> {
    struct Cursor<'a> {
        bytes: &'a [u8],
        pos: usize,
    }
    impl<'a> Cursor<'a> {
        fn next_byte(&mut self) -> Option<u8> {
            let b = *self.bytes.get(self.pos)?;
            self.pos += 1;
            Some(b)
        }
        fn read_arg(&mut self, ai: u8) -> Option<u64> {
            match ai {
                0..=23 => Some(u64::from(ai)),
                24 => Some(u64::from(self.next_byte()?)),
                25 => {
                    let s = self.bytes.get(self.pos..self.pos + 2)?;
                    self.pos += 2;
                    Some(u64::from(u16::from_be_bytes([s[0], s[1]])))
                }
                26 => {
                    let s = self.bytes.get(self.pos..self.pos + 4)?;
                    self.pos += 4;
                    Some(u64::from(u32::from_be_bytes([s[0], s[1], s[2], s[3]])))
                }
                27 => {
                    let s = self.bytes.get(self.pos..self.pos + 8)?;
                    self.pos += 8;
                    Some(u64::from_be_bytes(s.try_into().ok()?))
                }
                _ => None,
            }
        }
        fn read_text(&mut self) -> Option<String> {
            let b = self.next_byte()?;
            let major = b >> 5;
            let ai = b & 31;
            if major != 3 {
                return None;
            }
            if ai == 31 {
                let mut out = String::new();
                while *self.bytes.get(self.pos)? != 0xff {
                    out.push_str(&self.read_text()?);
                }
                self.pos += 1;
                return Some(out);
            }
            let len = usize::try_from(self.read_arg(ai)?).ok()?;
            let slice = self.bytes.get(self.pos..self.pos + len)?;
            self.pos += len;
            std::str::from_utf8(slice).ok().map(str::to_owned)
        }
        fn skip_value(&mut self, depth: usize) -> Option<()> {
            if depth > 32 {
                return None;
            }
            let b = self.next_byte()?;
            let major = b >> 5;
            let ai = b & 31;
            match major {
                0 | 1 => {
                    let _ = self.read_arg(ai)?;
                }
                2 | 3 => {
                    if ai == 31 {
                        while *self.bytes.get(self.pos)? != 0xff {
                            self.skip_value(depth + 1)?;
                        }
                        self.pos += 1;
                    } else {
                        let len = usize::try_from(self.read_arg(ai)?).ok()?;
                        self.bytes.get(self.pos..self.pos + len)?;
                        self.pos += len;
                    }
                }
                4 => {
                    if ai == 31 {
                        while *self.bytes.get(self.pos)? != 0xff {
                            self.skip_value(depth + 1)?;
                        }
                        self.pos += 1;
                    } else {
                        let count = usize::try_from(self.read_arg(ai)?).ok()?;
                        for _ in 0..count {
                            self.skip_value(depth + 1)?;
                        }
                    }
                }
                5 => {
                    if ai == 31 {
                        while *self.bytes.get(self.pos)? != 0xff {
                            self.skip_value(depth + 1)?;
                            self.skip_value(depth + 1)?;
                        }
                        self.pos += 1;
                    } else {
                        let pairs = usize::try_from(self.read_arg(ai)?).ok()?;
                        for _ in 0..pairs {
                            self.skip_value(depth + 1)?;
                            self.skip_value(depth + 1)?;
                        }
                    }
                }
                6 => {
                    let _ = self.read_arg(ai)?;
                    self.skip_value(depth + 1)?;
                }
                7 => match ai {
                    0..=23 => {}
                    24 => {
                        self.next_byte()?;
                    }
                    25 => {
                        self.bytes.get(self.pos..self.pos + 2)?;
                        self.pos += 2;
                    }
                    26 => {
                        self.bytes.get(self.pos..self.pos + 4)?;
                        self.pos += 4;
                    }
                    27 => {
                        self.bytes.get(self.pos..self.pos + 8)?;
                        self.pos += 8;
                    }
                    _ => return None,
                },
                _ => return None,
            }
            Some(())
        }
    }

    let mut cur = Cursor { bytes, pos: 0 };
    let head = cur.next_byte()?;
    if (head >> 5) != 5 {
        return None;
    }
    let ai = head & 31;
    let indefinite = ai == 31;
    let count = if indefinite {
        None
    } else {
        Some(usize::try_from(cur.read_arg(ai)?).ok()?)
    };
    let mut mint = None;
    let mut unit = None;
    let mut seen = 0usize;
    loop {
        if let Some(limit) = count {
            if seen == limit {
                break;
            }
        } else if *cur.bytes.get(cur.pos)? == 0xff {
            cur.pos += 1;
            break;
        }
        let key = cur.read_text()?;
        match key.as_str() {
            "m" => mint = Some(cur.read_text()?),
            "u" => unit = Some(cur.read_text()?),
            _ => cur.skip_value(0)?,
        }
        seen += 1;
    }
    if cur.pos != cur.bytes.len() {
        return None;
    }
    Some((mint?, unit))
}

fn parse_json_v3_mints_and_unit(input: &str) -> Option<(Vec<String>, Option<String>)> {
    struct Json<'a> {
        bytes: &'a [u8],
        pos: usize,
    }
    impl<'a> Json<'a> {
        fn skip_ws(&mut self) {
            while let Some(&b) = self.bytes.get(self.pos) {
                if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                    self.pos += 1;
                } else {
                    break;
                }
            }
        }
        fn peek(&mut self) -> Option<u8> {
            self.skip_ws();
            self.bytes.get(self.pos).copied()
        }
        fn expect(&mut self, ch: u8) -> Option<()> {
            if self.peek()? == ch {
                self.pos += 1;
                Some(())
            } else {
                None
            }
        }
        fn read_string(&mut self) -> Option<String> {
            self.expect(b'"')?;
            let mut out = String::new();
            while let Some(&b) = self.bytes.get(self.pos) {
                self.pos += 1;
                match b {
                    b'"' => return Some(out),
                    b'\\' => {
                        let esc = *self.bytes.get(self.pos)?;
                        self.pos += 1;
                        match esc {
                            b'"' => out.push('"'),
                            b'\\' => out.push('\\'),
                            b'/' => out.push('/'),
                            b'b' => out.push('\x08'),
                            b'f' => out.push('\x0c'),
                            b'n' => out.push('\n'),
                            b'r' => out.push('\r'),
                            b't' => out.push('\t'),
                            b'u' => {
                                let hex =
                                    std::str::from_utf8(self.bytes.get(self.pos..self.pos + 4)?)
                                        .ok()?;
                                self.pos += 4;
                                let code = u32::from_str_radix(hex, 16).ok()?;
                                out.push(char::from_u32(code)?);
                            }
                            _ => return None,
                        }
                    }
                    0x00..=0x1f => return None,
                    _ => {
                        self.pos -= 1;
                        let rest = std::str::from_utf8(&self.bytes[self.pos..]).ok()?;
                        let ch = rest.chars().next()?;
                        out.push(ch);
                        self.pos += ch.len_utf8();
                    }
                }
            }
            None
        }
        fn skip_value(&mut self, depth: usize) -> Option<()> {
            if depth > 32 {
                return None;
            }
            match self.peek()? {
                b'"' => {
                    let _ = self.read_string()?;
                }
                b'{' => {
                    self.pos += 1;
                    if self.peek()? == b'}' {
                        self.pos += 1;
                        return Some(());
                    }
                    loop {
                        let _ = self.read_string()?;
                        self.expect(b':')?;
                        self.skip_value(depth + 1)?;
                        match self.peek()? {
                            b',' => self.pos += 1,
                            b'}' => {
                                self.pos += 1;
                                break;
                            }
                            _ => return None,
                        }
                    }
                }
                b'[' => {
                    self.pos += 1;
                    if self.peek()? == b']' {
                        self.pos += 1;
                        return Some(());
                    }
                    loop {
                        self.skip_value(depth + 1)?;
                        match self.peek()? {
                            b',' => self.pos += 1,
                            b']' => {
                                self.pos += 1;
                                break;
                            }
                            _ => return None,
                        }
                    }
                }
                b't' => {
                    if self.bytes.get(self.pos..self.pos + 4) == Some(b"true") {
                        self.pos += 4;
                    } else {
                        return None;
                    }
                }
                b'f' => {
                    if self.bytes.get(self.pos..self.pos + 5) == Some(b"false") {
                        self.pos += 5;
                    } else {
                        return None;
                    }
                }
                b'n' => {
                    if self.bytes.get(self.pos..self.pos + 4) == Some(b"null") {
                        self.pos += 4;
                    } else {
                        return None;
                    }
                }
                b'-' | b'0'..=b'9' => {
                    while let Some(&b) = self.bytes.get(self.pos) {
                        if matches!(b, b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E') {
                            self.pos += 1;
                        } else {
                            break;
                        }
                    }
                }
                _ => return None,
            }
            Some(())
        }
    }

    let mut json = Json {
        bytes: input.as_bytes(),
        pos: 0,
    };
    json.expect(b'{')?;
    let mut mints = Vec::new();
    let mut unit = None;
    if json.peek()? != b'}' {
        loop {
            let key = json.read_string()?;
            json.expect(b':')?;
            match key.as_str() {
                "unit" => {
                    if json.peek()? == b'n' {
                        json.skip_value(0)?;
                    } else {
                        unit = Some(json.read_string()?);
                    }
                }
                "token" => {
                    json.expect(b'[')?;
                    if json.peek()? != b']' {
                        loop {
                            json.expect(b'{')?;
                            let mut entry_mint = None;
                            if json.peek()? != b'}' {
                                loop {
                                    let entry_key = json.read_string()?;
                                    json.expect(b':')?;
                                    if entry_key == "mint" {
                                        entry_mint = Some(json.read_string()?);
                                    } else {
                                        json.skip_value(0)?;
                                    }
                                    match json.peek()? {
                                        b',' => json.pos += 1,
                                        b'}' => {
                                            json.pos += 1;
                                            break;
                                        }
                                        _ => return None,
                                    }
                                }
                            } else {
                                json.pos += 1;
                            }
                            mints.push(entry_mint?);
                            match json.peek()? {
                                b',' => json.pos += 1,
                                b']' => {
                                    json.pos += 1;
                                    break;
                                }
                                _ => return None,
                            }
                        }
                    } else {
                        json.pos += 1;
                    }
                }
                _ => json.skip_value(0)?,
            }
            match json.peek()? {
                b',' => json.pos += 1,
                b'}' => {
                    json.pos += 1;
                    break;
                }
                _ => return None,
            }
        }
    }
    json.skip_ws();
    if json.pos != json.bytes.len() {
        return None;
    }
    Some((mints, unit))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cashu_v3_mint_validation_rejects_mismatched_mint_before_wallet_call() {
        // {"token":[{"mint":"http://127.0.0.1:9999","proofs":[]}],"unit":"sat"}
        let raw = r#"{"token":[{"mint":"http://127.0.0.1:9999","proofs":[]}],"unit":"sat"}"#;
        let b64 = encode_base64url(raw.as_bytes());
        let token = format!("cashuA{b64}");
        assert!(validate_cashu_token_mint(&token, "https://mint.example").is_err());
        assert!(validate_cashu_token_mint(&token, "http://127.0.0.1:9999/").is_ok());
    }

    #[test]
    fn cashu_v4_cbor_mint_validation_rejects_mismatched_mint_before_wallet_call() {
        // CBOR map(2): "m" -> "https://evil.test", "u" -> "sat"
        let mut cbor = vec![0xa2, 0x61, b'm', 0x71];
        cbor.extend_from_slice(b"https://evil.test");
        cbor.extend_from_slice(&[0x61, b'u', 0x63, b's', b'a', b't']);
        let token = format!("cashuB{}", encode_base64url(&cbor));
        assert!(validate_cashu_token_mint(&token, "https://mint.example").is_err());
        assert!(validate_cashu_token_mint(&token, "https://evil.test").is_ok());
    }

    fn encode_base64url(bytes: &[u8]) -> String {
        const TABLE: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
        let mut out = String::new();
        for chunk in bytes.chunks(3) {
            let b0 = u32::from(chunk[0]);
            let b1 = u32::from(*chunk.get(1).unwrap_or(&0));
            let b2 = u32::from(*chunk.get(2).unwrap_or(&0));
            let n = (b0 << 16) | (b1 << 8) | b2;
            out.push(TABLE[((n >> 18) & 63) as usize] as char);
            out.push(TABLE[((n >> 12) & 63) as usize] as char);
            if chunk.len() > 1 {
                out.push(TABLE[((n >> 6) & 63) as usize] as char);
            }
            if chunk.len() > 2 {
                out.push(TABLE[(n & 63) as usize] as char);
            }
        }
        out
    }
}
