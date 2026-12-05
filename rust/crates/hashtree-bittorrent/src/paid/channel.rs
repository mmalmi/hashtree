//! Protected `ht_pay` channel carried inside BEP 10 extended messages.
//!
//! BitTorrent peer connections are not strongly authenticated or encrypted by
//! default. Before any bearer `AccountId` or Cashu token crosses the wire,
//! buyer and seller establish a forward-secret, seller-authenticated AES-256-GCM
//! channel bound to the exact torrent infohash(es) and the seller's static
//! X25519 key.

use aes_gcm::{
    aead::{Aead, KeyInit, Payload},
    Aes256Gcm, Nonce,
};
use hkdf::Hkdf;
use rand::RngCore;
use sha2::{Digest, Sha256};
use std::fmt;
use std::str::FromStr;
use x25519_dalek::{PublicKey, StaticSecret};

use crate::{Error, Result};

pub const MAX_FRAME_BYTES: usize = 96 * 1024;
const TAG_CLIENT_HELLO: u8 = 0x01;
const TAG_SERVER_HELLO: u8 = 0x02;
const TAG_ENCRYPTED: u8 = 0x03;

const CLIENT_HELLO_LEN: usize = 1 + 32 + 32;
const SERVER_HELLO_LEN: usize = 1 + 32 + 32 + 32 + 16;
const ENCRYPTED_OVERHEAD: usize = 1 + 8 + 16;

const DIR_C2S: u8 = 1;
const DIR_S2C: u8 = 2;

/// Cryptographic public identity of a paid BitTorrent seller (X25519).
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SellerPublicKey([u8; 32]);

impl SellerPublicKey {
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    pub fn to_hex(&self) -> String {
        hex::encode(self.0)
    }

    pub fn from_hex(text: &str) -> Result<Self> {
        let bytes = hex::decode(text.trim())
            .map_err(|_| Error::Invalid("seller public key must be 64 hex characters".into()))?;
        let array: [u8; 32] = bytes
            .try_into()
            .map_err(|_| Error::Invalid("seller public key must be 32 bytes (64 hex)".into()))?;
        Ok(Self(array))
    }
}

impl fmt::Debug for SellerPublicKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SellerPublicKey({})", self.to_hex())
    }
}

impl fmt::Display for SellerPublicKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl FromStr for SellerPublicKey {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        Self::from_hex(s)
    }
}

impl serde::Serialize for SellerPublicKey {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_hex())
    }
}

/// Static X25519 identity of a paid BitTorrent seeder.
#[derive(Clone)]
pub struct SellerIdentity {
    secret: StaticSecret,
    public: SellerPublicKey,
}

impl SellerIdentity {
    pub fn generate() -> Self {
        let mut bytes = [0u8; 32];
        rand::thread_rng().fill_bytes(&mut bytes);
        Self::from_bytes(bytes)
    }

    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        let secret = StaticSecret::from(bytes);
        let public = SellerPublicKey(PublicKey::from(&secret).to_bytes());
        Self { secret, public }
    }

    pub fn to_bytes(&self) -> [u8; 32] {
        self.secret.to_bytes()
    }

    pub fn public_key(&self) -> SellerPublicKey {
        self.public
    }
}

impl fmt::Debug for SellerIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SellerIdentity")
            .field("public", &self.public)
            .finish_non_exhaustive()
    }
}

/// Canonical domain-separated torrent binding derived from v1/v2 infohashes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TorrentBinding([u8; 32]);

impl TorrentBinding {
    pub fn from_info_hashes(v1: Option<[u8; 20]>, v2: Option<[u8; 32]>) -> Result<Self> {
        if v1.is_none() && v2.is_none() {
            return Err(Error::Invalid(
                "torrent has neither v1 nor v2 infohash".into(),
            ));
        }
        let mut hasher = Sha256::new();
        hasher.update(b"ht_pay/torrent/1");
        match v1 {
            Some(hash) => {
                hasher.update([1u8]);
                hasher.update(hash);
            }
            None => hasher.update([0u8]),
        }
        match v2 {
            Some(hash) => {
                hasher.update([1u8]);
                hasher.update(hash);
            }
            None => hasher.update([0u8]),
        }
        let digest = hasher.finalize();
        let mut out = [0u8; 32];
        out.copy_from_slice(&digest);
        Ok(Self(out))
    }

    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

fn transcript_hash(
    torrent: &TorrentBinding,
    buyer_eph_pk: &[u8; 32],
    seller_static_pk: &[u8; 32],
    seller_eph_pk: &[u8; 32],
) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(b"ht_pay/hs/1");
    hasher.update(torrent.as_bytes());
    hasher.update(buyer_eph_pk);
    hasher.update(seller_static_pk);
    hasher.update(seller_eph_pk);
    let digest = hasher.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

fn derive_keys(
    transcript: &[u8; 32],
    dh_ee: &[u8; 32],
    dh_es: &[u8; 32],
) -> Result<([u8; 32], [u8; 32])> {
    let mut ikm = [0u8; 64];
    ikm[..32].copy_from_slice(dh_ee);
    ikm[32..].copy_from_slice(dh_es);
    let hk = Hkdf::<Sha256>::new(Some(transcript), &ikm);
    let mut c2s = [0u8; 32];
    let mut s2c = [0u8; 32];
    hk.expand(b"ht_pay/c2s/1", &mut c2s)
        .map_err(|_| Error::Engine("ht_pay key derivation failed".into()))?;
    hk.expand(b"ht_pay/s2c/1", &mut s2c)
        .map_err(|_| Error::Engine("ht_pay key derivation failed".into()))?;
    Ok((c2s, s2c))
}

fn make_nonce(dir: u8, seq: u64) -> [u8; 12] {
    let mut nonce = [0u8; 12];
    nonce[0] = dir;
    nonce[4..12].copy_from_slice(&seq.to_be_bytes());
    nonce
}

fn make_aad(transcript: &[u8; 32], dir: u8, seq: u64) -> [u8; 41] {
    let mut aad = [0u8; 41];
    aad[..32].copy_from_slice(transcript);
    aad[32] = dir;
    aad[33..41].copy_from_slice(&seq.to_be_bytes());
    aad
}

fn random_secret() -> StaticSecret {
    let mut bytes = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut bytes);
    StaticSecret::from(bytes)
}

fn ct_eq_32(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Client-side handshake state waiting for `ServerHello`.
pub struct ClientHandshake {
    eph_sk: StaticSecret,
    eph_pk: [u8; 32],
    torrent: TorrentBinding,
    expected_seller: Option<SellerPublicKey>,
}

impl ClientHandshake {
    pub fn start(
        torrent: TorrentBinding,
        expected_seller: Option<SellerPublicKey>,
    ) -> (Self, Vec<u8>) {
        let eph_sk = random_secret();
        let eph_pk = PublicKey::from(&eph_sk).to_bytes();
        let mut msg = Vec::with_capacity(CLIENT_HELLO_LEN);
        msg.push(TAG_CLIENT_HELLO);
        msg.extend_from_slice(&eph_pk);
        msg.extend_from_slice(torrent.as_bytes());
        (
            Self {
                eph_sk,
                eph_pk,
                torrent,
                expected_seller,
            },
            msg,
        )
    }

    pub fn finish(self, server_hello: &[u8]) -> Result<(SellerPublicKey, ProtectedChannel)> {
        if server_hello.len() != SERVER_HELLO_LEN || server_hello[0] != TAG_SERVER_HELLO {
            return Err(Error::Engine("invalid ht_pay server hello".into()));
        }
        let mut seller_static_bytes = [0u8; 32];
        seller_static_bytes.copy_from_slice(&server_hello[1..33]);
        let seller_key = SellerPublicKey(seller_static_bytes);
        if let Some(expected) = self.expected_seller {
            if !ct_eq_32(seller_key.as_bytes(), expected.as_bytes()) {
                return Err(Error::Engine(
                    "seller identity did not match pinned key".into(),
                ));
            }
        }
        let mut seller_eph_bytes = [0u8; 32];
        seller_eph_bytes.copy_from_slice(&server_hello[33..65]);
        let mut torrent_bytes = [0u8; 32];
        torrent_bytes.copy_from_slice(&server_hello[65..97]);
        if !ct_eq_32(&torrent_bytes, self.torrent.as_bytes()) {
            return Err(Error::Engine(
                "seller ht_pay handshake bound to a different torrent".into(),
            ));
        }
        let confirm_tag = &server_hello[97..113];

        let dh_ee = self
            .eph_sk
            .diffie_hellman(&PublicKey::from(seller_eph_bytes));
        let dh_es = self
            .eph_sk
            .diffie_hellman(&PublicKey::from(seller_static_bytes));
        if !dh_ee.was_contributory() || !dh_es.was_contributory() {
            return Err(Error::Engine(
                "non-contributory X25519 key in ht_pay handshake".into(),
            ));
        }
        let transcript = transcript_hash(
            &self.torrent,
            &self.eph_pk,
            &seller_static_bytes,
            &seller_eph_bytes,
        );
        let (c2s, s2c) = derive_keys(&transcript, dh_ee.as_bytes(), dh_es.as_bytes())?;
        let recv_cipher = Aes256Gcm::new_from_slice(&s2c)
            .map_err(|_| Error::Engine("ht_pay cipher init failed".into()))?;
        let aad0 = make_aad(&transcript, DIR_S2C, 0);
        let nonce0 = make_nonce(DIR_S2C, 0);
        let confirmed = recv_cipher
            .decrypt(
                &Nonce::from(nonce0),
                Payload {
                    msg: confirm_tag,
                    aad: &aad0,
                },
            )
            .map_err(|_| Error::Engine("ht_pay seller handshake authentication failed".into()))?;
        if !confirmed.is_empty() {
            return Err(Error::Engine(
                "invalid ht_pay handshake confirmation".into(),
            ));
        }
        let send_cipher = Aes256Gcm::new_from_slice(&c2s)
            .map_err(|_| Error::Engine("ht_pay cipher init failed".into()))?;
        Ok((
            seller_key,
            ProtectedChannel {
                transcript,
                send_dir: DIR_C2S,
                recv_dir: DIR_S2C,
                send_cipher,
                recv_cipher,
                send_seq: 1,
                last_recv_seq: 0,
            },
        ))
    }
}

/// Seller-side handshake: consumes `ClientHello`, emits `ServerHello` and channel.
pub fn accept_client_hello(
    identity: &SellerIdentity,
    torrent: TorrentBinding,
    client_hello: &[u8],
) -> Result<(Vec<u8>, ProtectedChannel)> {
    if client_hello.len() != CLIENT_HELLO_LEN || client_hello[0] != TAG_CLIENT_HELLO {
        return Err(Error::Engine("invalid ht_pay client hello".into()));
    }
    let mut buyer_eph_bytes = [0u8; 32];
    buyer_eph_bytes.copy_from_slice(&client_hello[1..33]);
    let mut torrent_bytes = [0u8; 32];
    torrent_bytes.copy_from_slice(&client_hello[33..65]);
    if !ct_eq_32(&torrent_bytes, torrent.as_bytes()) {
        return Err(Error::Engine(
            "client ht_pay handshake bound to a different torrent".into(),
        ));
    }

    let seller_eph_sk = random_secret();
    let seller_eph_pk = PublicKey::from(&seller_eph_sk).to_bytes();
    let buyer_eph = PublicKey::from(buyer_eph_bytes);
    let dh_ee = seller_eph_sk.diffie_hellman(&buyer_eph);
    let dh_es = identity.secret.diffie_hellman(&buyer_eph);
    if !dh_ee.was_contributory() || !dh_es.was_contributory() {
        return Err(Error::Engine(
            "non-contributory X25519 key in ht_pay handshake".into(),
        ));
    }
    let seller_static_pk = *identity.public_key().as_bytes();
    let transcript = transcript_hash(
        &torrent,
        &buyer_eph_bytes,
        &seller_static_pk,
        &seller_eph_pk,
    );
    let (c2s, s2c) = derive_keys(&transcript, dh_ee.as_bytes(), dh_es.as_bytes())?;
    let send_cipher = Aes256Gcm::new_from_slice(&s2c)
        .map_err(|_| Error::Engine("ht_pay cipher init failed".into()))?;
    let recv_cipher = Aes256Gcm::new_from_slice(&c2s)
        .map_err(|_| Error::Engine("ht_pay cipher init failed".into()))?;

    let aad0 = make_aad(&transcript, DIR_S2C, 0);
    let nonce0 = make_nonce(DIR_S2C, 0);
    let confirm_tag = send_cipher
        .encrypt(
            &Nonce::from(nonce0),
            Payload {
                msg: b"",
                aad: &aad0,
            },
        )
        .map_err(|_| Error::Engine("ht_pay handshake confirmation failed".into()))?;
    if confirm_tag.len() != 16 {
        return Err(Error::Engine("unexpected AEAD tag size".into()));
    }

    let mut server_hello = Vec::with_capacity(SERVER_HELLO_LEN);
    server_hello.push(TAG_SERVER_HELLO);
    server_hello.extend_from_slice(&seller_static_pk);
    server_hello.extend_from_slice(&seller_eph_pk);
    server_hello.extend_from_slice(torrent.as_bytes());
    server_hello.extend_from_slice(&confirm_tag);

    Ok((
        server_hello,
        ProtectedChannel {
            transcript,
            send_dir: DIR_S2C,
            recv_dir: DIR_C2S,
            send_cipher,
            recv_cipher,
            send_seq: 1,
            last_recv_seq: 0,
        },
    ))
}

/// An authenticated, forward-secret AEAD channel bound to one seller & torrent.
pub struct ProtectedChannel {
    transcript: [u8; 32],
    send_dir: u8,
    recv_dir: u8,
    send_cipher: Aes256Gcm,
    recv_cipher: Aes256Gcm,
    send_seq: u64,
    last_recv_seq: u64,
}

impl ProtectedChannel {
    pub fn seal(&mut self, plaintext: &[u8]) -> Result<Vec<u8>> {
        if plaintext.len() > MAX_FRAME_BYTES - ENCRYPTED_OVERHEAD {
            return Err(Error::Invalid("ht_pay frame exceeds size limit".into()));
        }
        let seq = self.send_seq;
        self.send_seq = self
            .send_seq
            .checked_add(1)
            .ok_or_else(|| Error::Engine("ht_pay channel sequence exhausted".into()))?;
        let nonce = make_nonce(self.send_dir, seq);
        let aad = make_aad(&self.transcript, self.send_dir, seq);
        let ciphertext = self
            .send_cipher
            .encrypt(
                &Nonce::from(nonce),
                Payload {
                    msg: plaintext,
                    aad: &aad,
                },
            )
            .map_err(|_| Error::Engine("ht_pay encryption failed".into()))?;
        let mut frame = Vec::with_capacity(1 + 8 + ciphertext.len());
        frame.push(TAG_ENCRYPTED);
        frame.extend_from_slice(&seq.to_be_bytes());
        frame.extend_from_slice(&ciphertext);
        Ok(frame)
    }

    pub fn open(&mut self, frame: &[u8]) -> Result<Vec<u8>> {
        if frame.len() < ENCRYPTED_OVERHEAD
            || frame.len() > MAX_FRAME_BYTES
            || frame[0] != TAG_ENCRYPTED
        {
            return Err(Error::Engine("invalid ht_pay encrypted frame".into()));
        }
        let seq = u64::from_be_bytes(frame[1..9].try_into().unwrap());
        if seq == 0 || seq <= self.last_recv_seq {
            return Err(Error::Engine(
                "replayed or out-of-order ht_pay frame".into(),
            ));
        }
        let nonce = make_nonce(self.recv_dir, seq);
        let aad = make_aad(&self.transcript, self.recv_dir, seq);
        let plaintext = self
            .recv_cipher
            .decrypt(
                &Nonce::from(nonce),
                Payload {
                    msg: &frame[9..],
                    aad: &aad,
                },
            )
            .map_err(|_| Error::Engine("ht_pay frame authentication failed".into()))?;
        self.last_recv_seq = seq;
        Ok(plaintext)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handshake_establishes_channel_and_blocks_replay_tampering_and_wrong_bindings() {
        let seller = SellerIdentity::generate();
        let binding = TorrentBinding::from_info_hashes(Some([7u8; 20]), None).unwrap();

        let (hs, client_hello) = ClientHandshake::start(binding, Some(seller.public_key()));
        let (server_hello, mut server_ch) =
            accept_client_hello(&seller, binding, &client_hello).unwrap();
        let (peer_pk, mut client_ch) = hs.finish(&server_hello).unwrap();
        assert_eq!(peer_pk, seller.public_key());

        let ct = client_ch.seal(b"secret account + cashu token").unwrap();
        // Ciphertext must not leak plaintext bearer bytes.
        assert!(!ct.windows(6).any(|w| w == b"secret"));
        assert_eq!(
            server_ch.open(&ct).unwrap(),
            b"secret account + cashu token"
        );

        // Replay rejected.
        assert!(server_ch.open(&ct).is_err());

        // Tampering rejected.
        let mut ct2 = server_ch.seal(b"reply payload").unwrap();
        let last = ct2.len() - 1;
        ct2[last] ^= 0x01;
        assert!(client_ch.open(&ct2).is_err());

        // Subsequent valid frame still works because last_recv_seq wasn't bumped on tamper.
        let ct3 = server_ch.seal(b"second reply").unwrap();
        assert_eq!(client_ch.open(&ct3).unwrap(), b"second reply");

        // Wrong pinned seller key rejected before channel opens.
        let other_seller = SellerIdentity::generate();
        let (hs_bad, ch_bad) = ClientHandshake::start(binding, Some(other_seller.public_key()));
        let (sh_bad, _) = accept_client_hello(&seller, binding, &ch_bad).unwrap();
        assert!(hs_bad.finish(&sh_bad).is_err());

        // Different torrent binding rejected.
        let other_torrent = TorrentBinding::from_info_hashes(Some([8u8; 20]), None).unwrap();
        let (_, ch_other) = ClientHandshake::start(binding, None);
        assert!(accept_client_hello(&seller, other_torrent, &ch_other).is_err());
    }
}
