//! Standard NIP-50 BM25 querying over routed post-search catalogs (`iris-social/routed-post-search-catalog@6`).

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use hashtree_core::{nhash_decode, Hash, Store};
use hashtree_index::routed::{
    open_routed_run, tokenize_field, Posting, RoutedError, StoredDocument, TermStats,
    POSTING_PART_WIDTH,
};
use nostr::Filter as NostrFilter;
use serde::Deserialize;

use super::catalog::open_routed_catalog;
use super::enrichment::extract_stem_tokens;
use crate::{stored_event_matches_filter_without_search, StoredNostrEvent};

const POSTING_SEPARATOR: char = '\0';

#[derive(Debug, Clone)]
pub struct RoutedSearchHit {
    pub id: String,
    pub score: f64,
    pub event: StoredNostrEvent,
}

#[derive(Debug, Clone, Default)]
pub struct RoutedSearchQueryOptions {
    pub limit: usize,
    pub kinds: Option<Vec<u32>>,
    pub authors: Option<Vec<String>>,
    pub since: Option<u64>,
    pub until: Option<u64>,
    pub sort_latest: bool,
}

#[derive(Deserialize)]
struct StoredEventEnvelope {
    event: StoredNostrEvent,
}

fn format_posting_key(term: &str, part_index: u64) -> String {
    format!("{term}{POSTING_SEPARATOR}{part_index:0POSTING_PART_WIDTH$}")
}

fn query_terms(query: &str) -> Vec<String> {
    let mut terms = Vec::new();
    let mut seen = HashSet::new();
    let tokenized = tokenize_field(&[query.to_owned()], 64);
    for occ in tokenized.occurrences {
        if seen.insert(occ.term.clone()) {
            terms.push(occ.term);
        }
    }
    for stem in extract_stem_tokens(&[query], 32) {
        if seen.insert(stem.clone()) {
            terms.push(stem);
        }
    }
    terms
}

/// Execute a BM25 keyword query over a routed catalog, returning ranked verified events.
pub async fn search_routed_catalog<S: Store>(
    store: Arc<S>,
    catalog_root: &Hash,
    query: &str,
    options: &RoutedSearchQueryOptions,
) -> hashtree_index::routed::Result<Vec<RoutedSearchHit>> {
    let limit = options.limit.max(1);
    let terms = query_terms(query);
    if terms.is_empty() {
        return Ok(Vec::new());
    }

    let manifest = open_routed_catalog(store.as_ref(), catalog_root).await?;
    if manifest.runs.is_empty() || manifest.scoring.document_count == 0 {
        return Ok(Vec::new());
    }

    let kind_filter: Option<HashSet<u32>> = options
        .kinds
        .as_ref()
        .filter(|k| !k.is_empty())
        .map(|k| k.iter().copied().collect());
    let author_filter: Option<HashSet<String>> = options
        .authors
        .as_ref()
        .filter(|a| !a.is_empty())
        .map(|a| a.iter().map(|s| s.to_ascii_lowercase()).collect());

    // Prune runs whose kind or time coverage cannot overlap the query bounds,
    // and order newest `until` first so recency queries prioritize recent runs.
    let mut matching_runs: Vec<_> = manifest
        .runs
        .iter()
        .filter(|run_desc| {
            if let Some(ref kinds) = kind_filter {
                if !run_desc.kinds.iter().any(|k| kinds.contains(k)) {
                    return false;
                }
            }
            if let Some(since) = options.since {
                if run_desc.until < since {
                    return false;
                }
            }
            if let Some(until) = options.until {
                if run_desc.since > until {
                    return false;
                }
            }
            true
        })
        .collect();
    matching_runs.sort_by(|a, b| {
        b.until
            .cmp(&a.until)
            .then_with(|| b.newest_batch_exclusive.cmp(&a.newest_batch_exclusive))
    });

    let mut active_runs = Vec::with_capacity(matching_runs.len());
    for run_desc in matching_runs {
        let run_hash = nhash_decode(&run_desc.root)?.hash;
        active_runs.push((
            run_desc.until,
            open_routed_run(Arc::clone(&store), run_hash).await?,
        ));
    }
    if active_runs.is_empty() {
        return Ok(Vec::new());
    }

    let total_docs = manifest.scoring.document_count as f64;
    let k1 = manifest.scoring.k1;
    let mut field_params: HashMap<&str, (f64, f64, f64)> = HashMap::new();
    for f in &manifest.scoring.fields {
        let avg_len = if f.populated_document_count > 0 {
            f.total_length as f64 / f.populated_document_count as f64
        } else {
            1.0
        };
        field_params.insert(f.name.as_str(), (f.boost, f.length_normalization, avg_len));
    }

    // Gather corpus-wide document frequency per query term across active runs.
    let mut run_term_stats: Vec<Vec<(String, TermStats)>> = Vec::with_capacity(active_runs.len());
    let mut corpus_df: HashMap<String, u64> = HashMap::new();
    for (_, run) in &active_runs {
        let mut stats_for_run = Vec::new();
        if let Some(ref terms_reader) = run.terms {
            for term in &terms {
                if let Some(raw) = terms_reader.get(term).await? {
                    let stats: TermStats = serde_json::from_str(&raw)?;
                    if stats.document_frequency > 0 && stats.posting_parts > 0 {
                        *corpus_df.entry(term.clone()).or_insert(0) += stats.document_frequency;
                        stats_for_run.push((term.clone(), stats));
                    }
                }
            }
        }
        run_term_stats.push(stats_for_run);
    }
    if corpus_df.is_empty() {
        return Ok(Vec::new());
    }

    // Score matching documents in each active run.
    let mut scored_hits: Vec<RoutedSearchHit> = Vec::new();
    let mut seen_ids: HashSet<String> = HashSet::new();

    for ((run_until, run), stats_list) in active_runs.iter().zip(run_term_stats) {
        if stats_list.is_empty() {
            continue;
        }
        let Some(ref postings_reader) = run.postings else {
            continue;
        };

        // Accumulate per-doc term-field frequencies and optional posting timestamp for this run.
        let mut doc_postings: HashMap<String, (Option<u64>, Vec<(String, BTreeMap<String, u64>)>)> =
            HashMap::new();
        for (term, stats) in &stats_list {
            for part_idx in 0..stats.posting_parts {
                let key = format_posting_key(term, part_idx);
                let Some(raw) = postings_reader.get(&key).await? else {
                    continue;
                };
                let postings: Vec<Posting> = serde_json::from_str(&raw)?;
                for posting in postings {
                    if let Some(ts) = posting.created_at {
                        if options.since.is_some_and(|s| ts < s)
                            || options.until.is_some_and(|u| ts > u)
                        {
                            continue;
                        }
                    }
                    let freqs: BTreeMap<String, u64> = posting
                        .fields
                        .into_iter()
                        .map(|(fname, pf)| (fname, pf.frequency))
                        .collect();
                    let entry = doc_postings
                        .entry(posting.id)
                        .or_insert_with(|| (posting.created_at, Vec::new()));
                    if entry.0.is_none() {
                        entry.0 = posting.created_at;
                    }
                    entry.1.push((term.clone(), freqs));
                }
            }
        }

        // Pre-rank candidates by posting timestamp (for `sort_latest`) or rough unweighted BM25
        // bound before fetching stored document blocks.
        let mut candidates: Vec<(String, u64, f64, Vec<(String, BTreeMap<String, u64>)>)> =
            doc_postings
                .into_iter()
                .map(|(doc_id, (posting_ts, matched))| {
                    let mut rough = 0.0f64;
                    for (term, freqs) in &matched {
                        let df = *corpus_df.get(term).unwrap_or(&1) as f64;
                        let idf = ((total_docs - df + 0.5) / (df + 0.5) + 1.0).ln().max(0.0);
                        let tf: f64 = freqs
                            .iter()
                            .map(|(fname, &f)| {
                                let boost = field_params.get(fname.as_str()).map_or(1.0, |p| p.0);
                                (f as f64) * boost
                            })
                            .sum();
                        rough += idf * ((tf * (k1 + 1.0)) / (tf + k1));
                    }
                    let ts = posting_ts.unwrap_or(*run_until);
                    (doc_id, ts, rough, matched)
                })
                .collect();
        candidates.sort_by(|a, b| {
            if options.sort_latest {
                b.1.cmp(&a.1)
                    .then_with(|| b.2.partial_cmp(&a.2).unwrap_or(Ordering::Equal))
                    .then_with(|| a.0.cmp(&b.0))
            } else {
                b.2.partial_cmp(&a.2)
                    .unwrap_or(Ordering::Equal)
                    .then_with(|| b.1.cmp(&a.1))
                    .then_with(|| a.0.cmp(&b.0))
            }
        });

        let inspect_cap = (limit.saturating_mul(8)).max(64).min(candidates.len());
        for (doc_id, _, _, matched) in candidates.into_iter().take(inspect_cap) {
            if !seen_ids.insert(doc_id.clone()) {
                continue;
            }
            let Some(raw_doc) = run.documents.get(&doc_id).await? else {
                continue;
            };
            let stored: StoredDocument = serde_json::from_str(&raw_doc)?;
            let Some(value_str) = stored.value.as_deref() else {
                continue;
            };
            let Ok(envelope) = serde_json::from_str::<StoredEventEnvelope>(value_str) else {
                continue;
            };
            let ev = envelope.event;
            if let Some(ref kinds) = kind_filter {
                if !kinds.contains(&ev.kind) {
                    continue;
                }
            }
            if let Some(ref authors) = author_filter {
                if !authors.contains(&ev.pubkey.to_ascii_lowercase()) {
                    continue;
                }
            }
            if let Some(since) = options.since {
                if ev.created_at < since {
                    continue;
                }
            }
            if let Some(until) = options.until {
                if ev.created_at > until {
                    continue;
                }
            }

            // Exact BM25F score using stored field lengths.
            let mut score = 0.0f64;
            for (term, freqs) in &matched {
                let df = *corpus_df.get(term).unwrap_or(&1) as f64;
                let idf = ((total_docs - df + 0.5) / (df + 0.5) + 1.0).ln().max(0.0);
                let mut weighted_tf = 0.0f64;
                for (fname, &freq) in freqs {
                    let Some(&(boost, b, avg_len)) = field_params.get(fname.as_str()) else {
                        continue;
                    };
                    let doc_len = stored.lengths.get(fname).copied().unwrap_or(1) as f64;
                    let norm = (1.0 - b) + b * (doc_len / avg_len.max(1.0));
                    weighted_tf += boost * (freq as f64) / norm.max(0.001);
                }
                if weighted_tf > 0.0 {
                    score += idf * ((weighted_tf * (k1 + 1.0)) / (weighted_tf + k1));
                }
            }
            if score > 0.0 {
                scored_hits.push(RoutedSearchHit {
                    id: doc_id,
                    score,
                    event: ev,
                });
            }
        }
    }

    scored_hits.sort_by(|a, b| {
        if options.sort_latest {
            b.event
                .created_at
                .cmp(&a.event.created_at)
                .then_with(|| b.score.partial_cmp(&a.score).unwrap_or(Ordering::Equal))
                .then_with(|| a.id.cmp(&b.id))
        } else {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(Ordering::Equal)
                .then_with(|| b.event.created_at.cmp(&a.event.created_at))
                .then_with(|| a.id.cmp(&b.id))
        }
    });
    scored_hits.truncate(limit);
    Ok(scored_hits)
}

fn parse_nip50_sort_extensions(raw: &str) -> (String, bool) {
    let mut sort_latest = false;
    let mut kept = Vec::new();
    for token in raw.split_whitespace() {
        let lower = token.to_ascii_lowercase();
        if lower == "sort:latest" || lower == "sort:newest" {
            sort_latest = true;
        } else if lower == "sort:relevance" {
            sort_latest = false;
        } else {
            kept.push(token);
        }
    }
    (kept.join(" "), sort_latest)
}

/// Answer a standard NIP-50 `nostr::Filter` (with `filter.search`) directly against a routed catalog.
///
/// Honors all standard Nostr filter fields (`search`, `kinds`, `authors`, `ids`, `since`, `until`,
/// generic `#e`/`#p`/`#t` tags, NIP-50 `sort:latest`/`sort:newest`, and `limit`).
pub async fn query_routed_catalog_with_filter<S: Store>(
    store: Arc<S>,
    catalog_root: &Hash,
    filter: &NostrFilter,
    limit: usize,
) -> hashtree_index::routed::Result<Vec<StoredNostrEvent>> {
    let effective_limit = filter.limit.map_or(limit, |fl| limit.min(fl));
    if effective_limit == 0 {
        return Ok(Vec::new());
    }
    let Some(raw_query) = filter
        .search
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Err(RoutedError::Invalid(
            "NIP-50 routed catalog query requires non-empty filter.search".into(),
        ));
    };
    let (query, sort_latest) = parse_nip50_sort_extensions(raw_query);
    if query.is_empty() {
        return Ok(Vec::new());
    }

    let options = RoutedSearchQueryOptions {
        limit: effective_limit.saturating_mul(4).max(effective_limit),
        kinds: filter
            .kinds
            .as_ref()
            .filter(|k| !k.is_empty())
            .map(|k| k.iter().map(|kind| u32::from(kind.as_u16())).collect()),
        authors: filter
            .authors
            .as_ref()
            .filter(|a| !a.is_empty())
            .map(|a| a.iter().map(|pk| pk.to_hex()).collect()),
        since: filter.since.map(|t| t.as_secs()),
        until: filter.until.map(|t| t.as_secs()),
        sort_latest,
    };

    let hits = search_routed_catalog(store, catalog_root, &query, &options).await?;
    let mut events = Vec::with_capacity(effective_limit.min(hits.len()));
    for hit in hits {
        if stored_event_matches_filter_without_search(filter, &hit.event) {
            events.push(hit.event);
            if events.len() >= effective_limit {
                break;
            }
        }
    }
    Ok(events)
}
