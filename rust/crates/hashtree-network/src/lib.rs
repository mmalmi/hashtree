//! Adaptive routing across opaque, hash-verified blob sources.
//!
//! Transport addresses, peer selection, settlement, and application writes
//! belong to route implementations and their owners. This crate supplies the
//! read-only outer router, a Store-shaped routed-read facade, and the explicit
//! boundary that owns one Hashtree mesh-forwarding decision.

mod blob_router;
mod mesh_forwarding_route;
mod root_bloom;
mod routed_store;

pub use blob_router::{
    BlobRouteCost, BlobRouteEntry, BlobRouteIdentity, BlobRouteOutcomeSnapshot, BlobRouter,
    BlobRouterConfig,
};
pub use mesh_forwarding_route::MeshForwardingRoute;
pub use root_bloom::{
    RootBloomError, RootBloomFilter, RootBloomTable, DEFAULT_MAX_MERGE_HOPS, DEFAULT_MAX_NEIGHBORS,
    DEFAULT_NEIGHBOR_TTL, DEFAULT_ROOT_BLOOM_BITS, DEFAULT_ROOT_BLOOM_K, MAX_MERGED_FILL_RATIO,
    MAX_ROOT_BLOOM_BITS, MAX_ROOT_BLOOM_K, MIN_ROOT_BLOOM_BITS, ROOT_BLOOM_CAPABILITY,
    ROOT_BLOOM_HEADER_BYTES, ROOT_BLOOM_MAGIC, ROOT_BLOOM_SERVICE_PORT,
};
pub use routed_store::RoutedStore;
