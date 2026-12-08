//! Content-addressed routed leveled-run BM25 search engine (`post-search-v5` wire format).
//!
//! Produces canonical binary packed pages, logarithmic page-router trees, routed
//! runs, and binary-carry leveled-run state that are byte-for-byte interoperable
//! with `@hashtree/index` TypeScript readers.

pub mod leveled_runs;
pub mod packed_branch;
pub mod packed_page;
pub mod page_router;
pub mod run;
pub mod tokenizer;

use serde::Serializer;
use std::cmp::Ordering;
use thiserror::Error;

pub use leveled_runs::{
    append_batch_run, complete_compaction, create_leveled_run_state, plan_publication,
    CompactionTask, CompactionTransition, LeveledRun, LeveledRunState, PublicationPlan,
    LEVELED_RUN_STATE_FORMAT, MAX_PUBLISHED_RUNS_PER_LEVEL,
};
pub use packed_branch::{PackedBranchSummary, PackedBranchWriter};
pub use packed_page::{
    decode_packed_page, encode_packed_page, packed_page_entry_byte_length, read_packed_page,
    write_packed_page, PackedPage, PackedPageKind, PACKED_PAGE_FORMAT, PACKED_PAGE_HEADER_BYTES,
    PACKED_PAGE_MAX_BYTES, PACKED_PAGE_MAX_ENTRIES, PACKED_PAGE_MAX_KEY_BYTES,
    PACKED_PAGE_MAX_VALUE_BYTES,
};
pub use page_router::{
    PageDescriptor, PageRouterIndex, PageRouterReader, PageRouterSummary, PageRouterWriter,
    PAGE_ROUTER_FORMAT, PAGE_ROUTER_MAX_CHILDREN, PAGE_ROUTER_MAX_HEIGHT,
    PAGE_ROUTER_MAX_METADATA_BYTES,
};
pub use run::{
    backfill_routed_run_timestamps, build_routed_base_run, compact_routed_runs, open_routed_run,
    prune_routed_run, FieldConfig, FieldManifest, Posting, PostingField, RoutedBaseRunBuildOptions,
    RoutedBranchManifest, RoutedCompactionOptions, RoutedRunBuild, RoutedRunManifest,
    RoutedRunPruneOutcome, RoutedRunReader, RoutedRunWriter, SearchDocument, StoredDocument,
    TermFieldSet, TermStats, POSTING_PART_WIDTH, ROUTED_NORMALIZATION, ROUTED_RUN_FORMAT,
    ROUTED_RUN_MAX_MANIFEST_BYTES, RUN_DEFAULT_MAX_DOCUMENTS, RUN_MAX_DOCUMENTS, RUN_MAX_FIELDS,
    RUN_MAX_RAW_DOCUMENT_BYTES, RUN_MAX_TOKENS_PER_FIELD, RUN_MAX_TOKEN_OCCURRENCES,
};
pub use tokenizer::{tokenize_field, TokenOccurrence, TokenizedField, MAX_TERM_BYTES};

#[derive(Debug, Error)]
pub enum RoutedError {
    #[error("store error: {0}")]
    Store(#[from] hashtree_core::StoreError),
    #[error("codec error: {0}")]
    Codec(#[from] hashtree_core::CodecError),
    #[error("nhash error: {0}")]
    NHash(#[from] hashtree_core::NHashError),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("{0}")]
    Invalid(String),
}

pub type Result<T> = std::result::Result<T, RoutedError>;

/// Compare two UTF-8 strings in ECMAScript UTF-16 code-unit order (`a < b`).
///
/// Identical to UTF-8 order for all BMP characters (`U+0000..=U+FFFF`), and matches
/// JavaScript `<` / `>` for supplementary planes (`U+10000..=U+10FFFF`) vs `U+E000..=U+FFFF`.
#[inline]
pub fn compare_utf16(left: &str, right: &str) -> Ordering {
    if left.is_ascii() && right.is_ascii() {
        return left.as_bytes().cmp(right.as_bytes());
    }
    left.encode_utf16().cmp(right.encode_utf16())
}

/// Wrapper implementing `Ord` via ECMAScript UTF-16 code-unit order.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Utf16Key(pub String);

impl PartialOrd for Utf16Key {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Utf16Key {
    fn cmp(&self, other: &Self) -> Ordering {
        compare_utf16(&self.0, &other.0)
    }
}

/// Serialize `f64` identically to JavaScript `JSON.stringify` (e.g. `1.0` -> `1`, `1.2` -> `1.2`).
pub fn serialize_js_f64<S>(value: &f64, serializer: S) -> std::result::Result<S::Ok, S::Error>
where
    S: Serializer,
{
    if value.is_finite() && value.fract() == 0.0 && value.abs() <= 9_007_199_254_740_991.0 {
        serializer.serialize_i64(*value as i64)
    } else {
        serializer.serialize_f64(*value)
    }
}

/// Encode a flat public directory `TreeNode` with links sorted canonically by ASCII name.
pub(crate) fn encode_public_dir(
    mut links: Vec<hashtree_core::Link>,
) -> Result<(Vec<u8>, hashtree_core::Hash)> {
    links.sort_by(|a, b| a.name.cmp(&b.name));
    let node = hashtree_core::TreeNode {
        node_type: hashtree_core::LinkType::Dir,
        links,
    };
    Ok(hashtree_core::encode_and_hash(&node)?)
}
