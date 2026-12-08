//! Routed BM25 run writer, reader, base-run builder, and streaming compactor (`iris-social/routed-post-search-run@2`).

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use hashtree_core::{decode_tree_node, sha256, Hash, Link, LinkType, Store};
use serde::{Deserialize, Serialize};

use super::packed_branch::{PackedBranchSummary, PackedBranchWriter};
use super::packed_page::{
    PackedPageKind, PACKED_PAGE_FORMAT, PACKED_PAGE_MAX_BYTES, PACKED_PAGE_MAX_VALUE_BYTES,
};
use super::page_router::{PageRouterReader, PAGE_ROUTER_FORMAT};
use super::tokenizer::tokenize_field;
use super::{compare_utf16, encode_public_dir, serialize_js_f64, Result, RoutedError, Utf16Key};

pub const ROUTED_RUN_FORMAT: &str = "iris-social/routed-post-search-run@2";
pub const ROUTED_NORMALIZATION: &str = "NFKC-lowercase@1";
pub const POSTING_PART_WIDTH: usize = 16;
pub const ROUTED_RUN_MAX_MANIFEST_BYTES: usize = 65_536;
pub const RUN_DEFAULT_MAX_DOCUMENTS: usize = 5_000;
pub const RUN_MAX_DOCUMENTS: usize = 5_000;
pub const RUN_MAX_TOKEN_OCCURRENCES: u64 = 1_000_000;
pub const RUN_MAX_RAW_DOCUMENT_BYTES: usize = 1_048_576;
pub const RUN_MAX_FIELDS: usize = 32;
pub const RUN_MAX_TOKENS_PER_FIELD: usize = 4_096;
pub const DEFAULT_K1: f64 = 1.2;

const MANIFEST_ENTRY: &str = "manifest.json";
const POSTING_SEPARATOR: char = '\0';

#[derive(Debug, Clone, PartialEq)]
pub struct FieldConfig {
    pub name: String,
    pub boost: f64,
    pub length_normalization: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FieldManifest {
    pub name: String,
    #[serde(serialize_with = "serialize_js_f64")]
    pub boost: f64,
    #[serde(serialize_with = "serialize_js_f64")]
    pub length_normalization: f64,
    pub total_length: u64,
    pub populated_document_count: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoutedBranchManifest {
    pub page_kind: PackedPageKind,
    pub entry_count: u64,
    pub min_key: String,
    pub max_key: String,
    pub height: usize,
    pub page_count: u64,
    pub router_node_count: u64,
    pub reachable_node_count: u64,
}

impl From<&PackedBranchSummary> for RoutedBranchManifest {
    fn from(s: &PackedBranchSummary) -> Self {
        Self {
            page_kind: s.router.page_kind,
            entry_count: s.entry_count,
            min_key: s.router.min_key.clone(),
            max_key: s.router.max_key.clone(),
            height: s.router.height,
            page_count: s.router.page_count,
            router_node_count: s.router.router_node_count,
            reachable_node_count: s.router.reachable_node_count,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoutedRunBranches {
    pub documents: RoutedBranchManifest,
    pub postings: Option<RoutedBranchManifest>,
    pub terms: Option<RoutedBranchManifest>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoutedRunManifest {
    pub format: String,
    pub packed_page_format: String,
    pub page_router_format: String,
    pub normalization: String,
    pub document_count: u64,
    pub term_count: u64,
    pub posting_count: u64,
    pub posting_part_count: u64,
    pub stored_value_count: u64,
    pub token_occurrence_count: u64,
    #[serde(serialize_with = "serialize_js_f64")]
    pub k1: f64,
    pub max_tokens_per_field: usize,
    pub fields: Vec<FieldManifest>,
    pub branches: RoutedRunBranches,
    pub reachable_node_count: u64,
}

impl RoutedRunManifest {
    pub fn total_page_count(&self) -> u64 {
        self.branches.documents.page_count
            + self.branches.postings.as_ref().map_or(0, |b| b.page_count)
            + self.branches.terms.as_ref().map_or(0, |b| b.page_count)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredDocument {
    pub lengths: BTreeMap<String, u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PostingField {
    pub frequency: u64,
    pub positions: Vec<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Posting {
    pub id: String,
    pub fields: BTreeMap<String, PostingField>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TermFieldSet {
    pub fields: Vec<String>,
    pub document_frequency: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TermStats {
    pub document_frequency: u64,
    pub field_sets: Vec<TermFieldSet>,
    pub posting_parts: u64,
}

#[derive(Debug, Clone)]
pub struct SearchDocument {
    pub id: String,
    pub fields: BTreeMap<String, Vec<String>>,
    pub created_at: Option<u64>,
    pub value: Option<String>,
}

#[derive(Debug, Clone)]
pub struct RoutedRunBuild {
    pub root: Hash,
    pub manifest: RoutedRunManifest,
}

#[derive(Debug, Clone)]
pub struct RoutedBaseRunBuildOptions {
    pub max_documents: usize,
    pub max_token_occurrences: u64,
    pub max_tokens_per_field: usize,
    pub max_reachable_node_count: Option<u64>,
    pub fields: Vec<FieldConfig>,
    pub document_target_page_bytes: usize,
    pub posting_target_page_bytes: usize,
    pub term_target_page_bytes: usize,
}

impl Default for RoutedBaseRunBuildOptions {
    fn default() -> Self {
        Self {
            max_documents: RUN_DEFAULT_MAX_DOCUMENTS,
            max_token_occurrences: RUN_MAX_TOKEN_OCCURRENCES,
            max_tokens_per_field: RUN_MAX_TOKENS_PER_FIELD,
            max_reachable_node_count: None,
            fields: vec![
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
                    name: "title".into(),
                    boost: 5.0,
                    length_normalization: 0.25,
                },
            ],
            document_target_page_bytes: PACKED_PAGE_MAX_BYTES,
            posting_target_page_bytes: PACKED_PAGE_MAX_BYTES,
            term_target_page_bytes: PACKED_PAGE_MAX_BYTES,
        }
    }
}

#[derive(Debug, Clone)]
pub struct RoutedCompactionOptions {
    pub max_output_reachable_node_count: Option<u64>,
    pub document_target_page_bytes: usize,
    pub posting_target_page_bytes: usize,
    pub term_target_page_bytes: usize,
}

impl Default for RoutedCompactionOptions {
    fn default() -> Self {
        Self {
            max_output_reachable_node_count: None,
            document_target_page_bytes: PACKED_PAGE_MAX_BYTES,
            posting_target_page_bytes: PACKED_PAGE_MAX_BYTES,
            term_target_page_bytes: PACKED_PAGE_MAX_BYTES,
        }
    }
}

pub fn posting_key(term: &str, part: u64) -> String {
    format!("{term}{POSTING_SEPARATOR}{part:016}")
}

pub fn parse_posting_key(key: &str) -> Result<(&str, u64)> {
    let sep = key
        .rfind(POSTING_SEPARATOR)
        .ok_or_else(|| RoutedError::Invalid(format!("invalid posting key: {key}")))?;
    if sep == 0 {
        return Err(RoutedError::Invalid(format!("invalid posting key: {key}")));
    }
    let term = &key[..sep];
    let suffix = &key[sep + 1..];
    if suffix.len() != POSTING_PART_WIDTH {
        return Err(RoutedError::Invalid(format!("invalid posting key: {key}")));
    }
    let part = suffix
        .parse::<u64>()
        .map_err(|_| RoutedError::Invalid(format!("invalid posting key: {key}")))?;
    Ok((term, part))
}

pub struct RoutedRunWriter<S: Store> {
    store: Arc<S>,
    documents: PackedBranchWriter<S>,
    postings: PackedBranchWriter<S>,
    terms: PackedBranchWriter<S>,
    document_count: u64,
    term_count: u64,
    posting_count: u64,
    stored_value_count: u64,
    token_occurrence_count: u64,
}

impl<S: Store> RoutedRunWriter<S> {
    pub fn new(
        store: Arc<S>,
        document_target_page_bytes: usize,
        posting_target_page_bytes: usize,
        term_target_page_bytes: usize,
    ) -> Result<Self> {
        Ok(Self {
            documents: PackedBranchWriter::new(
                Arc::clone(&store),
                PackedPageKind::Documents,
                document_target_page_bytes,
            )?,
            postings: PackedBranchWriter::new(
                Arc::clone(&store),
                PackedPageKind::Postings,
                posting_target_page_bytes,
            )?,
            terms: PackedBranchWriter::new(
                Arc::clone(&store),
                PackedPageKind::Terms,
                term_target_page_bytes,
            )?,
            store,
            document_count: 0,
            term_count: 0,
            posting_count: 0,
            stored_value_count: 0,
            token_occurrence_count: 0,
        })
    }

    pub async fn append_document(&mut self, id: String, doc: &StoredDocument) -> Result<()> {
        let raw = serde_json::to_string(doc)?;
        if doc.value.is_some() {
            self.stored_value_count += 1;
        }
        self.document_count += 1;
        self.documents.append(id, raw).await
    }

    pub async fn append_posting_part(
        &mut self,
        term: &str,
        part: u64,
        raw_part_json: String,
        posting_count: u64,
        token_occurrences: u64,
    ) -> Result<()> {
        self.posting_count += posting_count;
        self.token_occurrence_count += token_occurrences;
        self.postings
            .append(posting_key(term, part), raw_part_json)
            .await
    }

    pub async fn append_term(&mut self, term: String, stats: &TermStats) -> Result<()> {
        let raw = serde_json::to_string(stats)?;
        self.term_count += 1;
        self.terms.append(term, raw).await
    }

    pub async fn finish(
        self,
        k1: f64,
        max_tokens_per_field: usize,
        fields: Vec<FieldManifest>,
        max_reachable_node_count: Option<u64>,
    ) -> Result<RoutedRunBuild> {
        let documents = self
            .documents
            .finish()
            .await?
            .ok_or_else(|| RoutedError::Invalid("routed run requires documents".into()))?;
        let postings = self.postings.finish().await?;
        let terms = self.terms.finish().await?;
        if postings.is_some() != terms.is_some() {
            return Err(RoutedError::Invalid(
                "routed postings and terms must both be present or absent".into(),
            ));
        }

        let reachable_node_count = 2
            + documents.router.reachable_node_count
            + postings
                .as_ref()
                .map_or(0, |b| b.router.reachable_node_count)
            + terms.as_ref().map_or(0, |b| b.router.reachable_node_count);
        if let Some(max) = max_reachable_node_count {
            if reachable_node_count > max {
                return Err(RoutedError::Invalid(
                    "routed run exceeds its reachable-node capacity".into(),
                ));
            }
        }

        let posting_part_count = postings.as_ref().map_or(0, |b| b.entry_count);
        let manifest = RoutedRunManifest {
            format: ROUTED_RUN_FORMAT.to_owned(),
            packed_page_format: PACKED_PAGE_FORMAT.to_owned(),
            page_router_format: PAGE_ROUTER_FORMAT.to_owned(),
            normalization: ROUTED_NORMALIZATION.to_owned(),
            document_count: self.document_count,
            term_count: self.term_count,
            posting_count: self.posting_count,
            posting_part_count,
            stored_value_count: self.stored_value_count,
            token_occurrence_count: self.token_occurrence_count,
            k1,
            max_tokens_per_field,
            fields,
            branches: RoutedRunBranches {
                documents: RoutedBranchManifest::from(&documents),
                postings: postings.as_ref().map(RoutedBranchManifest::from),
                terms: terms.as_ref().map(RoutedBranchManifest::from),
            },
            reachable_node_count,
        };

        let manifest_bytes = serde_json::to_vec(&manifest)?;
        if manifest_bytes.is_empty() || manifest_bytes.len() > ROUTED_RUN_MAX_MANIFEST_BYTES {
            return Err(RoutedError::Invalid(
                "routed run manifest exceeds byte bound".into(),
            ));
        }
        let manifest_len = manifest_bytes.len() as u64;
        let manifest_hash = sha256(&manifest_bytes);
        self.store.put(manifest_hash, manifest_bytes).await?;

        let mut links = vec![
            Link {
                hash: documents.router.hash,
                name: Some("documents".to_owned()),
                size: documents.router.reachable_node_count,
                key: None,
                link_type: LinkType::Dir,
                meta: None,
            },
            Link {
                hash: manifest_hash,
                name: Some(MANIFEST_ENTRY.to_owned()),
                size: manifest_len,
                key: None,
                link_type: LinkType::Blob,
                meta: None,
            },
        ];
        if let (Some(postings), Some(terms)) = (postings, terms) {
            links.push(Link {
                hash: postings.router.hash,
                name: Some("postings".to_owned()),
                size: postings.router.reachable_node_count,
                key: None,
                link_type: LinkType::Dir,
                meta: None,
            });
            links.push(Link {
                hash: terms.router.hash,
                name: Some("terms".to_owned()),
                size: terms.router.reachable_node_count,
                key: None,
                link_type: LinkType::Dir,
                meta: None,
            });
        }
        let (dir_bytes, root) = encode_public_dir(links)?;
        self.store.put(root, dir_bytes).await?;

        Ok(RoutedRunBuild { root, manifest })
    }
}

/// Build one level-0 routed run from in-memory documents.
pub async fn build_routed_base_run<S: Store>(
    store: Arc<S>,
    mut documents: Vec<SearchDocument>,
    options: &RoutedBaseRunBuildOptions,
) -> Result<RoutedRunBuild> {
    if documents.is_empty() || documents.len() > options.max_documents.min(RUN_MAX_DOCUMENTS) {
        return Err(RoutedError::Invalid(format!(
            "routed base run requires 1-{} documents (got {})",
            options.max_documents.min(RUN_MAX_DOCUMENTS),
            documents.len()
        )));
    }
    let mut fields = options.fields.clone();
    fields.sort_by(|a, b| compare_utf16(&a.name, &b.name));
    if fields.is_empty() || fields.len() > RUN_MAX_FIELDS {
        return Err(RoutedError::Invalid("invalid field schema".into()));
    }

    documents.sort_by(|a, b| compare_utf16(&a.id, &b.id));
    for w in documents.windows(2) {
        if w[0].id == w[1].id {
            return Err(RoutedError::Invalid(format!(
                "duplicate document id: {}",
                w[0].id
            )));
        }
    }

    let mut writer = RoutedRunWriter::new(
        store,
        options.document_target_page_bytes,
        options.posting_target_page_bytes,
        options.term_target_page_bytes,
    )?;

    let mut field_totals = vec![0u64; fields.len()];
    let mut field_populated = vec![0u64; fields.len()];
    let mut postings_by_term: BTreeMap<Utf16Key, Vec<Posting>> = BTreeMap::new();
    let mut total_occurrences = 0u64;

    for doc in &documents {
        let mut lengths = BTreeMap::new();
        let mut doc_postings: BTreeMap<Utf16Key, BTreeMap<String, PostingField>> = BTreeMap::new();

        for (field_idx, field_cfg) in fields.iter().enumerate() {
            let raw_values = doc
                .fields
                .get(&field_cfg.name)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let tokenized = tokenize_field(raw_values, options.max_tokens_per_field);
            lengths.insert(field_cfg.name.clone(), tokenized.length as u64);
            field_totals[field_idx] += tokenized.length as u64;
            if tokenized.length > 0 {
                field_populated[field_idx] += 1;
            }
            total_occurrences += tokenized.occurrences.len() as u64;
            if total_occurrences > options.max_token_occurrences {
                return Err(RoutedError::Invalid(
                    "routed base run exceeds token occurrence capacity".into(),
                ));
            }
            for occ in tokenized.occurrences {
                let pf = doc_postings
                    .entry(Utf16Key(occ.term))
                    .or_default()
                    .entry(field_cfg.name.clone())
                    .or_insert_with(|| PostingField {
                        frequency: 0,
                        positions: Vec::new(),
                    });
                pf.frequency += 1;
                pf.positions.push(occ.position);
            }
        }

        let stored = StoredDocument {
            lengths,
            value: doc.value.clone(),
        };
        writer.append_document(doc.id.clone(), &stored).await?;

        for (term_key, pfields) in doc_postings {
            postings_by_term.entry(term_key).or_default().push(Posting {
                id: doc.id.clone(),
                fields: pfields,
                created_at: doc.created_at,
            });
        }
    }

    for (term_key, postings) in postings_by_term {
        let stats = write_term_postings(&mut writer, &term_key.0, postings.into_iter()).await?;
        writer.append_term(term_key.0, &stats).await?;
    }

    let manifest_fields = fields
        .iter()
        .enumerate()
        .map(|(i, f)| FieldManifest {
            name: f.name.clone(),
            boost: f.boost,
            length_normalization: f.length_normalization,
            total_length: field_totals[i],
            populated_document_count: field_populated[i],
        })
        .collect();

    writer
        .finish(
            DEFAULT_K1,
            options.max_tokens_per_field,
            manifest_fields,
            options.max_reachable_node_count,
        )
        .await
}

/// Write a stream of postings (already sorted by `posting.id`) into bounded posting parts and compute `TermStats`.
async fn write_term_postings<S: Store>(
    writer: &mut RoutedRunWriter<S>,
    term: &str,
    postings: impl Iterator<Item = Posting>,
) -> Result<TermStats> {
    let mut part_index = 0u64;
    let mut part_buf = String::from("[");
    let mut part_count = 0u64;
    let mut part_occurrences = 0u64;
    let mut doc_freq = 0u64;
    let mut field_sets: BTreeMap<Utf16Key, (Vec<String>, u64)> = BTreeMap::new();

    for posting in postings {
        let mut occ = 0u64;
        let field_names: Vec<String> = posting.fields.keys().cloned().collect();
        for pf in posting.fields.values() {
            occ += pf.frequency;
        }
        let fs_key = Utf16Key(serde_json::to_string(&field_names)?);
        let entry = field_sets.entry(fs_key).or_insert_with(|| (field_names, 0));
        entry.1 += 1;
        doc_freq += 1;

        let encoded = serde_json::to_string(&posting)?;
        let sep_len = usize::from(part_count > 0);
        // Reserve 1 byte for closing `]`.
        if part_count > 0
            && part_buf.len() + sep_len + encoded.len() + 1 > PACKED_PAGE_MAX_VALUE_BYTES
        {
            part_buf.push(']');
            writer
                .append_posting_part(
                    term,
                    part_index,
                    std::mem::replace(&mut part_buf, String::from("[")),
                    part_count,
                    part_occurrences,
                )
                .await?;
            part_index += 1;
            part_count = 0;
            part_occurrences = 0;
        }
        if 2 + encoded.len() > PACKED_PAGE_MAX_VALUE_BYTES {
            return Err(RoutedError::Invalid(format!(
                "single posting exceeds page value bound: {}",
                posting.id
            )));
        }
        if part_count > 0 {
            part_buf.push(',');
        }
        part_buf.push_str(&encoded);
        part_count += 1;
        part_occurrences += occ;
    }

    if part_count > 0 {
        part_buf.push(']');
        writer
            .append_posting_part(term, part_index, part_buf, part_count, part_occurrences)
            .await?;
        part_index += 1;
    }

    let field_sets_vec = field_sets
        .into_values()
        .map(|(fields, document_frequency)| TermFieldSet {
            fields,
            document_frequency,
        })
        .collect();

    Ok(TermStats {
        document_frequency: doc_freq,
        field_sets: field_sets_vec,
        posting_parts: part_index,
    })
}

/// Reader for an existing routed run (manifest + branch readers).
pub struct RoutedRunReader<S: Store> {
    pub root: Hash,
    pub manifest: RoutedRunManifest,
    pub documents: PageRouterReader<S>,
    pub postings: Option<PageRouterReader<S>>,
    pub terms: Option<PageRouterReader<S>>,
}

pub async fn open_routed_run<S: Store>(store: Arc<S>, root: Hash) -> Result<RoutedRunReader<S>> {
    let root_bytes = store
        .get(&root)
        .await?
        .ok_or_else(|| RoutedError::Invalid("missing routed run root block".into()))?;
    let node = decode_tree_node(&root_bytes)?;
    let manifest_link = node
        .links
        .iter()
        .find(|l| l.name.as_deref() == Some(MANIFEST_ENTRY))
        .ok_or_else(|| RoutedError::Invalid("missing routed run manifest.json link".into()))?;
    let manifest_bytes = store
        .get(&manifest_link.hash)
        .await?
        .ok_or_else(|| RoutedError::Invalid("missing routed run manifest.json block".into()))?;
    let manifest: RoutedRunManifest = serde_json::from_slice(&manifest_bytes)?;
    if manifest.format != ROUTED_RUN_FORMAT {
        return Err(RoutedError::Invalid(format!(
            "unsupported routed run format: {}",
            manifest.format
        )));
    }
    let find_dir = |name: &str| -> Result<Hash> {
        node.links
            .iter()
            .find(|l| l.name.as_deref() == Some(name) && l.link_type == LinkType::Dir)
            .map(|l| l.hash)
            .ok_or_else(|| RoutedError::Invalid(format!("missing routed run branch: {name}")))
    };

    let documents = PageRouterReader::open(Arc::clone(&store), find_dir("documents")?).await?;
    let postings = if manifest.branches.postings.is_some() {
        Some(PageRouterReader::open(Arc::clone(&store), find_dir("postings")?).await?)
    } else {
        None
    };
    let terms = if manifest.branches.terms.is_some() {
        Some(PageRouterReader::open(Arc::clone(&store), find_dir("terms")?).await?)
    } else {
        None
    };

    Ok(RoutedRunReader {
        root,
        manifest,
        documents,
        postings,
        terms,
    })
}

/// Page-by-page entry cursor for bounded-memory streaming merges.
struct BranchEntryCursor<S: Store> {
    reader: PageRouterReader<S>,
    page_hashes: Vec<Hash>,
    next_page: usize,
    entries: std::vec::IntoIter<(String, String)>,
    current: Option<(String, String)>,
}

impl<S: Store> BranchEntryCursor<S> {
    async fn open(reader: PageRouterReader<S>) -> Result<Self> {
        let page_hashes = reader.collect_page_hashes().await?;
        let mut cursor = Self {
            reader,
            page_hashes,
            next_page: 0,
            entries: Vec::new().into_iter(),
            current: None,
        };
        cursor.advance().await?;
        Ok(cursor)
    }

    async fn advance(&mut self) -> Result<()> {
        if let Some(item) = self.entries.next() {
            self.current = Some(item);
            return Ok(());
        }
        while self.next_page < self.page_hashes.len() {
            let hash = self.page_hashes[self.next_page];
            self.next_page += 1;
            let page = self.reader.read_page(&hash).await?;
            self.entries = page.entries.into_iter();
            if let Some(item) = self.entries.next() {
                self.current = Some(item);
                return Ok(());
            }
        }
        self.current = None;
        Ok(())
    }
}

/// Posting-by-posting streaming cursor over a `postings` branch.
struct PostingCursor<S: Store> {
    inner: Option<BranchEntryCursor<S>>,
    current_term: String,
    part_postings: std::vec::IntoIter<Posting>,
    current: Option<(String, Posting)>,
}

impl<S: Store> PostingCursor<S> {
    async fn open(reader: Option<PageRouterReader<S>>) -> Result<Self> {
        let inner = match reader {
            Some(r) => Some(BranchEntryCursor::open(r).await?),
            None => None,
        };
        let mut cursor = Self {
            inner,
            current_term: String::new(),
            part_postings: Vec::new().into_iter(),
            current: None,
        };
        cursor.advance().await?;
        Ok(cursor)
    }

    async fn advance(&mut self) -> Result<()> {
        if let Some(p) = self.part_postings.next() {
            self.current = Some((self.current_term.clone(), p));
            return Ok(());
        }
        let Some(inner) = self.inner.as_mut() else {
            self.current = None;
            return Ok(());
        };
        while let Some((key, val)) = inner.current.take() {
            let (term, _part) = parse_posting_key(&key)?;
            let term = term.to_owned();
            let postings: Vec<Posting> = serde_json::from_str(&val)?;
            inner.advance().await?;
            self.current_term = term;
            self.part_postings = postings.into_iter();
            if let Some(p) = self.part_postings.next() {
                self.current = Some((self.current_term.clone(), p));
                return Ok(());
            }
        }
        self.current = None;
        Ok(())
    }

    async fn drain_term(&mut self, term: &str) -> Result<Vec<Posting>> {
        let mut out = Vec::new();
        while self.current.as_ref().is_some_and(|(t, _)| t == term) {
            let (_, posting) = self.current.take().unwrap();
            out.push(posting);
            self.advance().await?;
        }
        Ok(out)
    }
}

/// Streaming merge of two disjoint routed runs without retaining either corpus in RAM.
pub async fn compact_routed_runs<S: Store>(
    store: Arc<S>,
    left_root: Hash,
    right_root: Hash,
    options: &RoutedCompactionOptions,
) -> Result<RoutedRunBuild> {
    let left = open_routed_run(Arc::clone(&store), left_root).await?;
    let right = open_routed_run(Arc::clone(&store), right_root).await?;

    if left.manifest.k1 != right.manifest.k1
        || left.manifest.max_tokens_per_field != right.manifest.max_tokens_per_field
        || left.manifest.fields.len() != right.manifest.fields.len()
        || left
            .manifest
            .fields
            .iter()
            .zip(&right.manifest.fields)
            .any(|(a, b)| {
                a.name != b.name
                    || a.boost != b.boost
                    || a.length_normalization != b.length_normalization
            })
    {
        return Err(RoutedError::Invalid(
            "cannot compact routed runs with incompatible scoring schemas".into(),
        ));
    }

    let mut writer = RoutedRunWriter::new(
        Arc::clone(&store),
        options.document_target_page_bytes,
        options.posting_target_page_bytes,
        options.term_target_page_bytes,
    )?;

    let field_names: Vec<String> = left
        .manifest
        .fields
        .iter()
        .map(|f| f.name.clone())
        .collect();
    let mut field_totals: BTreeMap<String, u64> =
        field_names.iter().map(|n| (n.clone(), 0)).collect();
    let mut field_populated: BTreeMap<String, u64> =
        field_names.iter().map(|n| (n.clone(), 0)).collect();

    // 1. Streaming merge documents in UTF-16 key order.
    let mut left_docs = BranchEntryCursor::open(left.documents).await?;
    let mut right_docs = BranchEntryCursor::open(right.documents).await?;
    while left_docs.current.is_some() || right_docs.current.is_some() {
        let take_left = match (&left_docs.current, &right_docs.current) {
            (Some((lk, _)), Some((rk, _))) => match compare_utf16(lk, rk) {
                Ordering::Less => true,
                Ordering::Greater => false,
                Ordering::Equal => {
                    return Err(RoutedError::Invalid(format!(
                        "duplicate document across compacted runs: {lk}"
                    )));
                }
            },
            (Some(_), None) => true,
            (None, Some(_)) => false,
            (None, None) => unreachable!(),
        };
        let (id, raw) = if take_left {
            let pair = left_docs.current.take().unwrap();
            left_docs.advance().await?;
            pair
        } else {
            let pair = right_docs.current.take().unwrap();
            right_docs.advance().await?;
            pair
        };
        let doc: StoredDocument = serde_json::from_str(&raw)?;
        for (name, &len) in &doc.lengths {
            if let Some(t) = field_totals.get_mut(name) {
                *t += len;
            }
            if len > 0 {
                if let Some(p) = field_populated.get_mut(name) {
                    *p += 1;
                }
            }
        }
        writer.append_document(id, &doc).await?;
    }

    // 2. Streaming merge terms and postings in UTF-16 key order.
    let mut left_terms = match left.terms {
        Some(r) => Some(BranchEntryCursor::open(r).await?),
        None => None,
    };
    let mut right_terms = match right.terms {
        Some(r) => Some(BranchEntryCursor::open(r).await?),
        None => None,
    };
    let mut left_postings = PostingCursor::open(left.postings).await?;
    let mut right_postings = PostingCursor::open(right.postings).await?;

    loop {
        let l_term = left_terms
            .as_ref()
            .and_then(|c| c.current.as_ref().map(|(k, _)| k.as_str()));
        let r_term = right_terms
            .as_ref()
            .and_then(|c| c.current.as_ref().map(|(k, _)| k.as_str()));
        let (term, has_left, has_right) = match (l_term, r_term) {
            (Some(l), Some(r)) => match compare_utf16(l, r) {
                Ordering::Less => (l.to_owned(), true, false),
                Ordering::Greater => (r.to_owned(), false, true),
                Ordering::Equal => (l.to_owned(), true, true),
            },
            (Some(l), None) => (l.to_owned(), true, false),
            (None, Some(r)) => (r.to_owned(), false, true),
            (None, None) => break,
        };
        if has_left {
            left_terms.as_mut().unwrap().advance().await?;
        }
        if has_right {
            right_terms.as_mut().unwrap().advance().await?;
        }

        let lp = if has_left {
            left_postings.drain_term(&term).await?
        } else {
            Vec::new()
        };
        let rp = if has_right {
            right_postings.drain_term(&term).await?
        } else {
            Vec::new()
        };

        // Merge sorted posting lists in UTF-16 document-id order.
        let merged = merge_posting_lists(lp, rp)?;
        let stats = write_term_postings(&mut writer, &term, merged.into_iter()).await?;
        writer.append_term(term, &stats).await?;
    }

    let merged_fields = left
        .manifest
        .fields
        .iter()
        .map(|f| FieldManifest {
            name: f.name.clone(),
            boost: f.boost,
            length_normalization: f.length_normalization,
            total_length: *field_totals.get(&f.name).unwrap_or(&0),
            populated_document_count: *field_populated.get(&f.name).unwrap_or(&0),
        })
        .collect();

    writer
        .finish(
            left.manifest.k1,
            left.manifest.max_tokens_per_field,
            merged_fields,
            options.max_output_reachable_node_count,
        )
        .await
}

/// Upgrade a legacy routed run whose postings lack `created_at` by extracting per-document
/// timestamps via `extract_timestamp` and rewriting the run canonically.
///
/// Returns `Ok(None)` immediately when the run has no postings or its postings already carry
/// `created_at`.
pub async fn backfill_routed_run_timestamps<S, F>(
    store: Arc<S>,
    run_root: Hash,
    options: &RoutedCompactionOptions,
    extract_timestamp: F,
) -> Result<Option<RoutedRunBuild>>
where
    S: Store,
    F: Fn(&StoredDocument) -> Option<u64>,
{
    let run = open_routed_run(Arc::clone(&store), run_root).await?;
    let mut postings_cursor = PostingCursor::open(run.postings).await?;
    let Some((_, first_posting)) = postings_cursor.current.as_ref() else {
        return Ok(None);
    };
    if first_posting.created_at.is_some() {
        return Ok(None);
    }

    let mut writer = RoutedRunWriter::new(
        Arc::clone(&store),
        options.document_target_page_bytes,
        options.posting_target_page_bytes,
        options.term_target_page_bytes,
    )?;

    let field_names: Vec<String> = run.manifest.fields.iter().map(|f| f.name.clone()).collect();
    let mut field_totals: BTreeMap<String, u64> =
        field_names.iter().map(|n| (n.clone(), 0)).collect();
    let mut field_populated: BTreeMap<String, u64> =
        field_names.iter().map(|n| (n.clone(), 0)).collect();
    let mut ts_by_id: std::collections::HashMap<String, u64> =
        std::collections::HashMap::with_capacity(run.manifest.document_count as usize);

    // 1. Stream documents once: record per-document timestamps and re-emit canonically.
    let mut docs_cursor = BranchEntryCursor::open(run.documents).await?;
    while let Some((id, raw)) = docs_cursor.current.take() {
        docs_cursor.advance().await?;
        let doc: StoredDocument = serde_json::from_str(&raw)?;
        if let Some(ts) = extract_timestamp(&doc) {
            ts_by_id.insert(id.clone(), ts);
        }
        for (name, &len) in &doc.lengths {
            if let Some(t) = field_totals.get_mut(name) {
                *t += len;
            }
            if len > 0 {
                if let Some(p) = field_populated.get_mut(name) {
                    *p += 1;
                }
            }
        }
        writer.append_document(id, &doc).await?;
    }

    // 2. Stream terms + postings, attaching `created_at` to each posting.
    let mut terms_cursor = match run.terms {
        Some(r) => Some(BranchEntryCursor::open(r).await?),
        None => None,
    };
    while let Some((term, _)) = terms_cursor.as_mut().and_then(|c| c.current.take()) {
        terms_cursor.as_mut().unwrap().advance().await?;
        let mut postings = postings_cursor.drain_term(&term).await?;
        for posting in &mut postings {
            if posting.created_at.is_none() {
                posting.created_at = ts_by_id.get(&posting.id).copied();
            }
        }
        let stats = write_term_postings(&mut writer, &term, postings.into_iter()).await?;
        writer.append_term(term, &stats).await?;
    }

    let merged_fields = run
        .manifest
        .fields
        .iter()
        .map(|f| FieldManifest {
            name: f.name.clone(),
            boost: f.boost,
            length_normalization: f.length_normalization,
            total_length: *field_totals.get(&f.name).unwrap_or(&0),
            populated_document_count: *field_populated.get(&f.name).unwrap_or(&0),
        })
        .collect();

    let built = writer
        .finish(
            run.manifest.k1,
            run.manifest.max_tokens_per_field,
            merged_fields,
            options.max_output_reachable_node_count,
        )
        .await?;
    Ok(Some(built))
}

#[derive(Debug, Clone)]
pub enum RoutedRunPruneOutcome {
    /// No documents matched `should_drop`; the existing run root is unchanged.
    Unchanged { root: Hash },
    /// Every document in the run matched `should_drop`; the caller should drop this run.
    Empty { dropped_ids: Vec<String> },
    /// A new canonical run was built with all matching documents and their postings removed.
    Pruned {
        build: Box<RoutedRunBuild>,
        dropped_ids: Vec<String>,
    },
}

/// Stream a single routed run and remove every document for which `should_drop(id, doc)`
/// returns `true`, stripping those document IDs from postings and recomputing field lengths,
/// term stats, and document counts without re-tokenizing retained documents.
pub async fn prune_routed_run<S, F>(
    store: Arc<S>,
    run_root: Hash,
    options: &RoutedCompactionOptions,
    mut should_drop: F,
) -> Result<RoutedRunPruneOutcome>
where
    S: Store,
    F: FnMut(&str, &StoredDocument) -> bool,
{
    let run = open_routed_run(Arc::clone(&store), run_root).await?;

    let mut writer = RoutedRunWriter::new(
        Arc::clone(&store),
        options.document_target_page_bytes,
        options.posting_target_page_bytes,
        options.term_target_page_bytes,
    )?;

    let field_names: Vec<String> = run.manifest.fields.iter().map(|f| f.name.clone()).collect();
    let mut field_totals: BTreeMap<String, u64> =
        field_names.iter().map(|n| (n.clone(), 0)).collect();
    let mut field_populated: BTreeMap<String, u64> =
        field_names.iter().map(|n| (n.clone(), 0)).collect();

    let mut dropped_set: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut dropped_ids: Vec<String> = Vec::new();
    let mut kept_count = 0u64;

    // 1. Stream documents in UTF-16 key order, dropping matching documents.
    let mut docs_cursor = BranchEntryCursor::open(run.documents).await?;
    while let Some((id, raw)) = docs_cursor.current.take() {
        docs_cursor.advance().await?;
        let doc: StoredDocument = serde_json::from_str(&raw)?;
        if should_drop(&id, &doc) {
            dropped_set.insert(id.clone());
            dropped_ids.push(id);
            continue;
        }
        kept_count += 1;
        for (name, &len) in &doc.lengths {
            if let Some(t) = field_totals.get_mut(name) {
                *t += len;
            }
            if len > 0 {
                if let Some(p) = field_populated.get_mut(name) {
                    *p += 1;
                }
            }
        }
        writer.append_document(id, &doc).await?;
    }

    if dropped_ids.is_empty() {
        return Ok(RoutedRunPruneOutcome::Unchanged { root: run_root });
    }
    if kept_count == 0 {
        return Ok(RoutedRunPruneOutcome::Empty { dropped_ids });
    }

    // 2. Stream terms + postings, filtering out dropped document IDs and removing
    //    terms whose posting lists become empty.
    let mut terms_cursor = match run.terms {
        Some(r) => Some(BranchEntryCursor::open(r).await?),
        None => None,
    };
    let mut postings_cursor = PostingCursor::open(run.postings).await?;
    while let Some((term, _)) = terms_cursor.as_mut().and_then(|c| c.current.take()) {
        terms_cursor.as_mut().unwrap().advance().await?;
        let mut postings = postings_cursor.drain_term(&term).await?;
        postings.retain(|p| !dropped_set.contains(&p.id));
        if postings.is_empty() {
            continue;
        }
        let stats = write_term_postings(&mut writer, &term, postings.into_iter()).await?;
        writer.append_term(term, &stats).await?;
    }

    let pruned_fields = run
        .manifest
        .fields
        .iter()
        .map(|f| FieldManifest {
            name: f.name.clone(),
            boost: f.boost,
            length_normalization: f.length_normalization,
            total_length: *field_totals.get(&f.name).unwrap_or(&0),
            populated_document_count: *field_populated.get(&f.name).unwrap_or(&0),
        })
        .collect();

    let build = writer
        .finish(
            run.manifest.k1,
            run.manifest.max_tokens_per_field,
            pruned_fields,
            options.max_output_reachable_node_count,
        )
        .await?;

    Ok(RoutedRunPruneOutcome::Pruned {
        build: Box::new(build),
        dropped_ids,
    })
}

fn merge_posting_lists(left: Vec<Posting>, right: Vec<Posting>) -> Result<Vec<Posting>> {
    if right.is_empty() {
        return Ok(left);
    }
    if left.is_empty() {
        return Ok(right);
    }
    let mut out = Vec::with_capacity(left.len() + right.len());
    let mut li = left.into_iter().peekable();
    let mut ri = right.into_iter().peekable();
    let mut seen_check: Option<BTreeSet<String>> = None;
    let _ = &mut seen_check;
    while li.peek().is_some() || ri.peek().is_some() {
        let take_left = match (li.peek(), ri.peek()) {
            (Some(a), Some(b)) => match compare_utf16(&a.id, &b.id) {
                Ordering::Less => true,
                Ordering::Greater => false,
                Ordering::Equal => {
                    return Err(RoutedError::Invalid(format!(
                        "duplicate posting document id across runs: {}",
                        a.id
                    )));
                }
            },
            (Some(_), None) => true,
            (None, Some(_)) => false,
            (None, None) => unreachable!(),
        };
        out.push(if take_left {
            li.next().unwrap()
        } else {
            ri.next().unwrap()
        });
    }
    Ok(out)
}
