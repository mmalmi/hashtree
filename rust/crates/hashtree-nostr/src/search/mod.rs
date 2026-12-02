//! Nostr search document enrichment, projection filters, routed catalog codec, and NIP-50 BM25 search
//! (`iris-social/routed-post-search-catalog@6`).

pub mod catalog;
pub mod enrichment;
pub mod projection;
pub mod query;

use hashtree_index::routed::FieldConfig;

pub const POST_SEARCH_DOCUMENT_FORMAT: &str = "iris-social/nostr-post-search-document@1";
pub const POST_SEARCH_NORMALIZATION: &str = "NFKC-lowercase@1";
pub const POST_SEARCH_VISIBLE_PROJECTION: &str = "nostr-visible-posts@1";
pub const POST_SEARCH_OVERLAY_STORE_FORMAT: &str = "iris-social/post-search-v5-overlay-store@1";
pub const POST_SEARCH_ROUTED_CATALOG_FORMAT: &str = "iris-social/routed-post-search-catalog@6";
pub const POST_SEARCH_ROUTED_CATALOG_PIN_PLANNING_LIMIT: u64 = 9_000_000;
pub const POST_SEARCH_ROUTED_CATALOG_DAEMON_HARD_LIMIT: u64 = 10_000_000;
pub const POST_SEARCH_ROUTED_CATALOG_MAX_LEVEL: u32 = 52;
pub const POST_SEARCH_ROUTED_CATALOG_MAX_RUNS: usize = 106;
pub const POST_SEARCH_ROUTED_CATALOG_MAX_RUNS_PER_LEVEL: usize = 2;

pub fn enriched_search_fields() -> Vec<FieldConfig> {
    vec![
        FieldConfig {
            name: "author".into(),
            boost: 2.5,
            length_normalization: 0.1,
        },
        FieldConfig {
            name: "content".into(),
            boost: 1.0,
            length_normalization: 0.75,
        },
        FieldConfig {
            name: "hashtags".into(),
            boost: 7.0,
            length_normalization: 0.1,
        },
        FieldConfig {
            name: "stems".into(),
            boost: 0.45,
            length_normalization: 0.6,
        },
        FieldConfig {
            name: "title".into(),
            boost: 5.0,
            length_normalization: 0.25,
        },
        FieldConfig {
            name: "topics".into(),
            boost: 1.8,
            length_normalization: 0.1,
        },
    ]
}

pub use catalog::{
    open_routed_catalog, write_routed_catalog, RoutedCatalogBuild, RoutedCatalogCompatibility,
    RoutedCatalogCoverage, RoutedCatalogManifest, RoutedCatalogOverlayDescriptor,
    RoutedCatalogRunDescriptor, RoutedCatalogRunInput, RoutedCatalogScoring, RoutedCatalogSource,
    WriteRoutedCatalogInput,
};
pub use enrichment::{
    classify_post_topics, create_enriched_post_search_document, extract_stem_tokens,
    fold_diacritics, stem_and_lemmatize_token, POST_SEARCH_TOPICS,
};
pub use projection::{
    author_cap_for_distance, can_admit_author_event, estimate_event_tokens,
    extract_valid_deletion_keys, is_protocol_noise_kind, is_useful_search_event,
    non_kind1_cap_for_distance, verify_stored_event, PROTOCOL_NOISE_KINDS,
};
pub use query::{
    query_routed_catalog_with_filter, search_routed_catalog, RoutedSearchHit,
    RoutedSearchQueryOptions,
};
