//! Canonical `iris-social/routed-post-search-catalog@1` writer and reader.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use hashtree_core::{
    decode_tree_node, encode_and_hash, nhash_decode, nhash_encode, sha256, Hash, Link, LinkType,
    Store, TreeNode,
};
use hashtree_index::routed::{
    open_routed_run, serialize_js_f64, FieldManifest, Result, RoutedError, PACKED_PAGE_FORMAT,
    PAGE_ROUTER_FORMAT, ROUTED_RUN_FORMAT,
};
use serde::{Deserialize, Serialize};

use super::{
    POST_SEARCH_NORMALIZATION, POST_SEARCH_OVERLAY_STORE_FORMAT, POST_SEARCH_ROUTED_CATALOG_FORMAT,
    POST_SEARCH_ROUTED_CATALOG_MAX_RUNS, POST_SEARCH_ROUTED_CATALOG_MAX_RUNS_PER_LEVEL,
    POST_SEARCH_ROUTED_CATALOG_PIN_PLANNING_LIMIT, POST_SEARCH_VISIBLE_PROJECTION,
};

const MANIFEST_ENTRY: &str = "manifest.json";
const MANIFEST_MAX_BYTES: usize = 256 * 1_024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoutedCatalogCoverage {
    pub event_count: u64,
    pub kinds: Vec<u32>,
    pub since: Option<u64>,
    pub until: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoutedCatalogSource {
    pub event_root: String,
    pub projection: String,
    pub coverage: RoutedCatalogCoverage,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoutedCatalogCompatibility {
    pub run_format: String,
    pub packed_page_format: String,
    pub page_router_format: String,
    pub overlay_format: String,
    pub normalization: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoutedCatalogScoring {
    pub document_count: u64,
    #[serde(serialize_with = "serialize_js_f64")]
    pub k1: f64,
    pub max_tokens_per_field: usize,
    pub fields: Vec<FieldManifest>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoutedCatalogRunDescriptor {
    pub entry: String,
    pub root: String,
    pub level: u32,
    pub oldest_batch: u64,
    pub newest_batch_exclusive: u64,
    pub document_count: u64,
    pub posting_count: u64,
    pub posting_part_count: u64,
    pub term_count: u64,
    pub stored_value_count: u64,
    pub token_occurrence_count: u64,
    pub page_count: u64,
    pub reachable_node_count: u64,
    pub kinds: Vec<u32>,
    pub since: u64,
    pub until: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoutedCatalogOverlayDescriptor {
    pub entry: String,
    pub root: String,
    pub exact_tombstone_count: u64,
    pub coordinate_state_count: u64,
    pub address_winner_count: u64,
    pub address_deletion_count: u64,
    pub page_count: u64,
    pub reachable_node_count: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoutedCatalogManifest {
    pub format: String,
    pub publisher_id: String,
    pub generated_at: u64,
    pub batch_size: u64,
    pub source: RoutedCatalogSource,
    pub compatibility: RoutedCatalogCompatibility,
    pub scoring: RoutedCatalogScoring,
    pub runs: Vec<RoutedCatalogRunDescriptor>,
    pub overlay: Option<RoutedCatalogOverlayDescriptor>,
    pub reachable_node_count: u64,
}

#[derive(Debug, Clone)]
pub struct RoutedCatalogRunInput {
    pub root: Hash,
    pub level: u32,
    pub oldest_batch: u64,
    pub newest_batch_exclusive: u64,
    pub kinds: Vec<u32>,
    pub since: u64,
    pub until: u64,
}

#[derive(Debug, Clone)]
pub struct WriteRoutedCatalogInput {
    pub publisher_id: String,
    pub generated_at: u64,
    pub batch_size: u64,
    pub source_event_root: String,
    pub runs: Vec<RoutedCatalogRunInput>,
    pub max_reachable_node_count: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct RoutedCatalogBuild {
    pub root: Hash,
    pub manifest: RoutedCatalogManifest,
}

pub fn run_entry_name(level: u32, oldest_batch: u64, newest_batch_exclusive: u64) -> String {
    format!("run-{level:02}-{oldest_batch}-{newest_batch_exclusive}")
}

/// Write a canonical `iris-social/routed-post-search-catalog@1` root directory and manifest.
pub async fn write_routed_catalog<S: Store>(
    store: Arc<S>,
    input: WriteRoutedCatalogInput,
) -> Result<RoutedCatalogBuild> {
    let publisher_id = input.publisher_id.to_lowercase();
    if publisher_id.len() != 64 || !publisher_id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(RoutedError::Invalid(
            "catalog publisher_id must be 64-hex".into(),
        ));
    }
    if input.runs.len() > POST_SEARCH_ROUTED_CATALOG_MAX_RUNS {
        return Err(RoutedError::Invalid("too many runs in catalog".into()));
    }

    let source_root_decoded = nhash_decode(&input.source_event_root)?;
    if source_root_decoded.decrypt_key.is_some() {
        return Err(RoutedError::Invalid(
            "source_event_root must be a public nhash".into(),
        ));
    }
    let source_event_root = nhash_encode(&source_root_decoded.hash)?;

    let mut run_descriptors = Vec::with_capacity(input.runs.len());
    let mut scoring_fields: Vec<FieldManifest> = Vec::new();
    let mut scoring_k1 = 1.2f64;
    let mut scoring_max_tokens = 4_096usize;
    let mut scoring_doc_count = 0u64;
    let mut level_counts: BTreeMap<u32, usize> = BTreeMap::new();
    let mut next_batch = 0u64;
    let mut all_kinds: BTreeSet<u32> = BTreeSet::new();
    let mut min_since: Option<u64> = None;
    let mut max_until: Option<u64> = None;
    let mut links = Vec::with_capacity(input.runs.len() + 1);

    for (index, run_input) in input.runs.iter().enumerate() {
        let opened = open_routed_run(Arc::clone(&store), run_input.root).await?;
        let m = &opened.manifest;

        let span = 1u64
            .checked_shl(run_input.level)
            .ok_or_else(|| RoutedError::Invalid("run level overflow".into()))?;
        if run_input.oldest_batch != next_batch
            || run_input.oldest_batch % span != 0
            || run_input.newest_batch_exclusive != run_input.oldest_batch + span
        {
            return Err(RoutedError::Invalid(
                "catalog runs contain an overlap, gap, or unaligned span".into(),
            ));
        }
        next_batch = run_input.newest_batch_exclusive;
        let count = level_counts.entry(run_input.level).or_insert(0);
        *count += 1;
        if *count > POST_SEARCH_ROUTED_CATALOG_MAX_RUNS_PER_LEVEL {
            return Err(RoutedError::Invalid(format!(
                "catalog exceeds max runs at level {}",
                run_input.level
            )));
        }

        if index == 0 {
            scoring_k1 = m.k1;
            scoring_max_tokens = m.max_tokens_per_field;
            scoring_fields = m
                .fields
                .iter()
                .map(|f| FieldManifest {
                    name: f.name.clone(),
                    boost: f.boost,
                    length_normalization: f.length_normalization,
                    total_length: 0,
                    populated_document_count: 0,
                })
                .collect();
        }
        scoring_doc_count += m.document_count;
        for (i, f) in m.fields.iter().enumerate() {
            scoring_fields[i].total_length += f.total_length;
            scoring_fields[i].populated_document_count += f.populated_document_count;
        }

        let mut kinds: Vec<u32> = run_input.kinds.clone();
        kinds.sort_unstable();
        kinds.dedup();
        for &k in &kinds {
            all_kinds.insert(k);
        }
        min_since = Some(min_since.map_or(run_input.since, |cur| cur.min(run_input.since)));
        max_until = Some(max_until.map_or(run_input.until, |cur| cur.max(run_input.until)));

        let entry = run_entry_name(
            run_input.level,
            run_input.oldest_batch,
            run_input.newest_batch_exclusive,
        );
        let root_nhash = nhash_encode(&run_input.root)?;
        links.push(Link {
            hash: run_input.root,
            name: Some(entry.clone()),
            size: m.reachable_node_count,
            key: None,
            link_type: LinkType::Dir,
            meta: None,
        });

        run_descriptors.push(RoutedCatalogRunDescriptor {
            entry,
            root: root_nhash,
            level: run_input.level,
            oldest_batch: run_input.oldest_batch,
            newest_batch_exclusive: run_input.newest_batch_exclusive,
            document_count: m.document_count,
            posting_count: m.posting_count,
            posting_part_count: m.posting_part_count,
            term_count: m.term_count,
            stored_value_count: m.stored_value_count,
            token_occurrence_count: m.token_occurrence_count,
            page_count: m.total_page_count(),
            reachable_node_count: m.reachable_node_count,
            kinds,
            since: run_input.since,
            until: run_input.until,
        });
    }

    let reachable_node_count = 2 + run_descriptors
        .iter()
        .map(|r| r.reachable_node_count)
        .sum::<u64>();
    let limit = input
        .max_reachable_node_count
        .unwrap_or(POST_SEARCH_ROUTED_CATALOG_PIN_PLANNING_LIMIT);
    if reachable_node_count >= limit {
        return Err(RoutedError::Invalid(
            "catalog exceeds reachable-node planning capacity".into(),
        ));
    }

    let coverage = if run_descriptors.is_empty() {
        RoutedCatalogCoverage {
            event_count: 0,
            kinds: Vec::new(),
            since: None,
            until: None,
        }
    } else {
        RoutedCatalogCoverage {
            event_count: scoring_doc_count,
            kinds: all_kinds.into_iter().collect(),
            since: min_since,
            until: max_until,
        }
    };

    let manifest = RoutedCatalogManifest {
        format: POST_SEARCH_ROUTED_CATALOG_FORMAT.to_owned(),
        publisher_id,
        generated_at: input.generated_at,
        batch_size: input.batch_size,
        source: RoutedCatalogSource {
            event_root: source_event_root,
            projection: POST_SEARCH_VISIBLE_PROJECTION.to_owned(),
            coverage,
        },
        compatibility: RoutedCatalogCompatibility {
            run_format: ROUTED_RUN_FORMAT.to_owned(),
            packed_page_format: PACKED_PAGE_FORMAT.to_owned(),
            page_router_format: PAGE_ROUTER_FORMAT.to_owned(),
            overlay_format: POST_SEARCH_OVERLAY_STORE_FORMAT.to_owned(),
            normalization: POST_SEARCH_NORMALIZATION.to_owned(),
        },
        scoring: RoutedCatalogScoring {
            document_count: scoring_doc_count,
            k1: scoring_k1,
            max_tokens_per_field: scoring_max_tokens,
            fields: scoring_fields,
        },
        runs: run_descriptors,
        overlay: None,
        reachable_node_count,
    };

    let manifest_bytes = serde_json::to_vec(&manifest)?;
    if manifest_bytes.is_empty() || manifest_bytes.len() > MANIFEST_MAX_BYTES {
        return Err(RoutedError::Invalid(
            "catalog manifest exceeds byte capacity".into(),
        ));
    }
    let manifest_len = manifest_bytes.len() as u64;
    let manifest_hash = sha256(&manifest_bytes);
    store.put(manifest_hash, manifest_bytes).await?;

    links.push(Link {
        hash: manifest_hash,
        name: Some(MANIFEST_ENTRY.to_owned()),
        size: manifest_len,
        key: None,
        link_type: LinkType::Blob,
        meta: None,
    });
    links.sort_by(|a, b| a.name.cmp(&b.name));
    let dir_node = TreeNode {
        node_type: LinkType::Dir,
        links,
    };
    let (dir_bytes, root) = encode_and_hash(&dir_node)?;
    store.put(root, dir_bytes).await?;

    Ok(RoutedCatalogBuild { root, manifest })
}

pub async fn open_routed_catalog<S: Store>(
    store: &S,
    root: &Hash,
) -> Result<RoutedCatalogManifest> {
    let dir_bytes = store
        .get(root)
        .await?
        .ok_or_else(|| RoutedError::Invalid("missing catalog root block".into()))?;
    let node = decode_tree_node(&dir_bytes)?;
    let manifest_link = node
        .links
        .iter()
        .find(|l| l.name.as_deref() == Some(MANIFEST_ENTRY))
        .ok_or_else(|| RoutedError::Invalid("missing catalog manifest.json link".into()))?;
    let bytes = store
        .get(&manifest_link.hash)
        .await?
        .ok_or_else(|| RoutedError::Invalid("missing catalog manifest.json block".into()))?;
    let manifest: RoutedCatalogManifest = serde_json::from_slice(&bytes)?;
    Ok(manifest)
}
