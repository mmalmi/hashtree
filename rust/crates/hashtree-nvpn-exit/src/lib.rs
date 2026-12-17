//! Pure-Rust Nostr VPN paid exit client, Cashu Spilman channels, and userspace
//! IPv4 / TCP / UDP / DNS / HTTP stack over FIPS.

pub mod control;
pub mod discovery;
pub mod error;
pub mod multi_exit;
pub mod net_stack;
pub mod spilman;
pub mod tunnel;

pub use control::{
    decode_control_frame, encode_control_frame, payment_envelope_id, price_due_msat, ControlFrame,
    FIPS_STATE_CONTROL_MAX_RECORD_BYTES, FIPS_STATE_CONTROL_PORT,
};
pub use discovery::{
    aggregate_exit_ratings, aggregate_exit_ratings_trusted, deduplicate_offers,
    discover_paid_exit_market, is_public_mint_url, normalize_mint_url, normalize_seller_pubkey,
    parse_paid_exit_offer, rank_automatic_exit_offers, DiscoveredExitMarket, ExitRatingSummary,
    PaidExitOffer, AUTO_EXIT_MAX_PRICE_MSAT_PER_GB, DEFAULT_EXIT_RELAYS, DEFAULT_FIPS_WS_SEEDS,
    EXIT_RATING_SCOPE, LEG_COOLDOWN_MS, PAID_ROUTE_OFFER_KIND, RATING_FACT_KIND,
};
pub use error::{ExitError, Result};
pub use multi_exit::{
    ExitSessionOptions, ExitSessionPool, MultiExitNetStack, SharedMultiExitStack,
    DEFAULT_AUTO_MULTI_EXITS, MAX_MANUAL_MULTI_EXITS,
};
pub use net_stack::{
    http_request_over_transport, DirectNetTransport, HttpResponse, NetStack, NetTransport,
    SharedNetStack, TcpStreamHandle, UdpSocketHandle, DEFAULT_TCP_MSS,
};
pub use spilman::{
    blind_message, channel_needs_renewal, channel_routing_expires_at_unix,
    compute_channel_secret_hex, compute_input_fee_sat, decode_cashu_token, encode_cashu_a_token,
    fetch_mint_active_sat_keyset, hash_to_curve, inverse_value_after_fees, offer_terms_worsened,
    open_spilman_channel, paid_route_collection_after_secs, reclaim_spilman_sender_change,
    recommended_channel_capacity_sat, refund_expired_spilman_channel, resolve_input_proof_keysets,
    restore_spilman_channel, select_proofs_for_min_funding, sign_spilman_commitment,
    split_ordered_amounts, unblind_signature, value_after_fees, CashuDleq, CashuProof,
    DecodedCashuToken, FileReclaimStore, MintKeysetEntry, MintKeysetInfo, OpenedSpilmanChannel,
    ReclaimStatus, SignedCommitment, SpilmanChannelParams, SpilmanReclaimRecord,
    CHANNEL_TARGET_BYTES, CHANNEL_TARGET_SECS, PAID_ROUTE_AUTO_MAX_CHANNEL_CAPACITY_SAT,
    PAID_ROUTE_MIN_CHANNEL_EXPIRY_SECS,
};
pub use tunnel::{
    reclaim_pending_spilman_channels, CashuFunder, ExitTunnelStats, IpPacketTunnel,
    NearCapacityCallback, NostrVpnExitTunnel, OpenExitTunnelOptions, StaticTokenFunder,
    MESH_TUNNEL_MTU,
};
