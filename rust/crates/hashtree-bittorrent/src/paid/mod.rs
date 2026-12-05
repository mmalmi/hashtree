//! Opt-in paid BitTorrent interoperability over BEP 10 `ht_pay`.
//!
//! Reuses `hashtree-paid-retrieval`'s `PaidBuyer`, `PaidSeller`, spending caps,
//! and canonical payment messages verbatim inside a forward-secret,
//! seller-authenticated channel bound to the exact torrent infohash(es).

pub(crate) mod buyer;
mod buyer_exchange;
mod buyer_state;
pub(crate) mod channel;
pub(crate) mod merkle;
pub(crate) mod protocol;
pub(crate) mod seller;
#[cfg(test)]
mod wire_tests;

pub use buyer::{PaidClientConfig, PaidPeerStats};
pub use channel::{SellerIdentity, SellerPublicKey, TorrentBinding};
pub use seller::PaidSeedConfig;
