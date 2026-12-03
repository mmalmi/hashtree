import { nhashEncode, type Store } from '@hashtree/core';
import type { StoredNostrEvent as RawEvent } from '../events.js';
import { parseStoredPostSearchDocument } from './postSearchDocumentCodec.js';
import { throwIfPostSearchAborted } from './postSearchAbort.js';
import {
  createPostSearchExecution,
  PostSearchExecution,
  selectBestPostSearchResults,
  takePostSearchIteratorBatch,
  type PostSearchExecutionInput,
} from './postSearchExecution.js';
import { postSearchExpansionTerm } from './postSearchExpansionHelpers.js';
import {
  countMatchedRoutedPhrases,
  globalTermFrequencies,
  parseRoutedQuery,
  preRankRoutedCandidates,
  scoreRoutedCandidate,
  scoringForRuns,
  type RoutedQuery,
  type RoutedScoringContext,
} from './postSearchV5RoutedQueryHelpers.js';
import { expandPostSearchV5RoutedTerm } from './postSearchV5RoutedQueryExpansion.js';
import {
  isPostSearchV5EventVisible,
  type PostSearchV5VisibilityOverlay,
} from './postSearchV5Overlay.js';
import { readPostSearchV5VisibilityOverlay } from './postSearchV5OverlayStore.js';
import type {
  PostSearchV5RoutedCatalogLookup,
  PostSearchV5RoutedCatalogRunDescriptor,
} from './postSearchV5RoutedCatalog.js';
import type {
  PostSearchV5Posting,
  PostSearchV5StoredDocument,
  PostSearchV5TermStats,
} from '@hashtree/index';

const DEFAULT_LIMIT = 20;
const MAX_LIMIT = 100;
const DEFAULT_MAX_SCANNED_POSTINGS = 250_000;
const HARD_MAX_SCANNED_POSTINGS = 1_000_000;
const DEFAULT_MAX_CANDIDATES = 50_000;
const HARD_MAX_CANDIDATES = 250_000;
const DEFAULT_DOCUMENT_CONCURRENCY = 16;
const MAX_DOCUMENT_CONCURRENCY = 32;
const OVERLAY_CACHE_LIMIT = 8;
const PRE_RANK_CANDIDATE_THRESHOLD = 12;
const FIRST_PROGRESS_BATCH_SIZE = 6;

export interface PostSearchV5RoutedSearchOptions {
  signal?: AbortSignal;
  limit?: number;
  operator?: 'or' | 'and';
  sort?: 'relevance' | 'latest';
  authors?: readonly string[];
  kinds?: readonly number[];
  since?: number;
  until?: number;
  maxScannedPostings?: number;
  maxCandidates?: number;
  documentConcurrency?: number;
  onProgress?: (response: PostSearchV5RoutedSearchResponse) => void;
}

export interface PostSearchV5RoutedSearchResult {
  event: RawEvent;
  score: number;
  matchedTerms: string[];
  matchedPhrases: number;
}

export interface PostSearchV5RoutedSearchResponse {
  results: PostSearchV5RoutedSearchResult[];
  exhaustive: boolean;
  scannedPostings: number;
  scannedCandidates: number;
}

type NormalizedOptions = {
  signal: AbortSignal | null;
  limit: number;
  operator: 'or' | 'and';
  sort: 'relevance' | 'latest';
  authors: Set<string> | null;
  kinds: Set<number> | null;
  since: number | null;
  until: number | null;
  maxScannedPostings: number;
  maxCandidates: number;
  documentConcurrency: number;
  onProgress: ((response: PostSearchV5RoutedSearchResponse) => void) | null;
};

type SelectedRun = {
  index: number;
  descriptor: PostSearchV5RoutedCatalogRunDescriptor;
  run: PostSearchV5RoutedCatalogLookup['runs'][number];
  terms: Map<string, PostSearchV5TermStats>;
};

type Candidate = {
  id: string;
  run: SelectedRun;
  postings: Map<string, PostSearchV5Posting>;
};

type PreparedCandidate = {
  candidate: Candidate;
  document: PostSearchV5StoredDocument;
  event: RawEvent;
  matchedTerms: string[];
  matchedPhrases: number;
};

type Query = RoutedQuery;
type ScoringContext = RoutedScoringContext;

/** Exact authenticated BM25F search until explicit safety bounds are reached. */
export class PostSearchV5RoutedSearch {
  private readonly overlayCache = new Map<string, Promise<PostSearchV5VisibilityOverlay>>();
  private readonly execution: PostSearchExecution;

  constructor(
    private readonly store: Store,
    execution?: PostSearchExecutionInput,
  ) {
    this.execution = createPostSearchExecution(execution);
  }

  async search(
    catalog: PostSearchV5RoutedCatalogLookup,
    queryText: string,
    options: PostSearchV5RoutedSearchOptions = {},
  ): Promise<PostSearchV5RoutedSearchResponse> {
    const normalized = normalizeOptions(options);
    throwIfPostSearchAborted(normalized.signal);
    const catalogHasStems = catalog.manifest.scoring.fields.some((field) => field.name === 'stems');
    let query = parseRoutedQuery(queryText, catalogHasStems);
    if (query.terms.length === 0 || normalized.limit === 0) {
      return emptyResponse();
    }
    let selected = await this.selectRuns(catalog, query.terms, normalized);
    let expansionExhaustive = true;
    const expansionTerm = hasSearchFilters(normalized)
      ? null
      : postSearchExpansionTerm(queryText, normalized.operator);
    if (expansionTerm && !globalTermFrequencies(selected, query.terms).size) {
      const expanded = await expandPostSearchV5RoutedTerm(
        catalog,
        expansionTerm,
        normalized.signal,
      );
      if (expanded.terms.length > 0) {
        query = {
          terms: expanded.terms,
          clauses: expanded.terms.map((term) => ({ exact: term, stem: null })),
          phrases: [],
        };
        selected = await this.selectRuns(catalog, query.terms, normalized);
        expansionExhaustive = expanded.exhaustive;
      }
    }
    const frequencies = globalTermFrequencies(selected, query.terms);
    const missingRequiredClause = query.clauses.some((clause) =>
      !frequencies.has(clause.exact) && (!clause.stem || !frequencies.has(clause.stem)));
    const missingPhraseTerm = query.phrases.some((phrase) =>
      phrase.some((term) => !frequencies.has(term)));
    if ((normalized.operator === 'and' && missingRequiredClause) || missingPhraseTerm) {
      return emptyResponse();
    }
    const scoring = scoringForRuns(selected);
    const collected = await collectCandidates(selected, query, frequencies, normalized, this.execution);
    const overlay = await this.overlay(catalog, normalized.signal);
    const byEvent = new Map<string, PostSearchV5RoutedSearchResult>();

    // Pre-rank candidates by posting BM25F score (or posting createdAt / run recency for Latest)
    // before reading packed document blocks over HTTP.
    const preferLatest = normalized.sort === 'latest';
    const comparator = preferLatest ? compareLatestResults : compareResults;
    const usePreRank = collected.candidates.size > PRE_RANK_CANDIDATE_THRESHOLD;
    const orderedCandidates = usePreRank
      ? preRankRoutedCandidates(collected.candidates, query, frequencies, scoring, normalized.operator, preferLatest)
      : collected.candidates.values();
    const legacyLatest = preferLatest && !allCandidatesHaveTimestamps(collected.candidates);
    const targetVerified = usePreRank
      ? (legacyLatest
        ? Math.max(normalized.limit * 4, 64)
        : hasSearchFilters(normalized)
          ? Math.max(normalized.limit * 2, 24)
          : Math.min(Math.max(normalized.limit + 4, 16), normalized.limit * 2))
      : Number.POSITIVE_INFINITY;
    const minInspected = usePreRank ? targetVerified : Number.POSITIVE_INFINITY;
    let inspectedCandidates = 0;
    let preRankTruncated = false;

    const candidates = orderedCandidates[Symbol.iterator]();
    while (true) {
      let batchLimit = usePreRank
        ? Math.min(
          this.execution.verificationBatchSize,
          Math.max(targetVerified - byEvent.size, minInspected - inspectedCandidates, 8),
        )
        : this.execution.verificationBatchSize;
      if (normalized.onProgress && byEvent.size === 0 && normalized.limit > FIRST_PROGRESS_BATCH_SIZE) {
        batchLimit = Math.min(batchLimit, FIRST_PROGRESS_BATCH_SIZE);
      }
      const candidateBatch = await this.execution.run(normalized.signal, () =>
        takePostSearchIteratorBatch(candidates, batchLimit));
      if (candidateBatch.length === 0) {
        break;
      }
      inspectedCandidates += candidateBatch.length;
      // Group batch lookups by (run, document id) so adjacent hits reuse the page cache.
      const orderedBatch = [...candidateBatch].sort((left, right) =>
        left.run.index - right.run.index || compareText(left.id, right.id));
      const loaded = await mapWithConcurrency(
        orderedBatch,
        Math.min(normalized.documentConcurrency, 8),
        async (candidate) => await this.prepareCandidate(
          candidate,
          query,
          normalized,
          overlay,
          scoring.fieldNames,
        ),
      );
      const prepared = loaded.filter((value): value is PreparedCandidate => value !== null);
      const valid = await this.execution.verifyEvents(
        prepared.map((candidate) => candidate.event),
        normalized.signal,
      );
      let addedInBatch = false;
      for (let index = 0; index < prepared.length; index += 1) {
        if (!valid[index]) {
          continue;
        }
        const result = await this.execution.run(normalized.signal, () =>
          scorePreparedCandidate(prepared[index]!, frequencies, scoring));
        const previous = byEvent.get(result.event.id);
        if (!previous || comparator(result, previous) < 0) {
          byEvent.set(result.event.id, result);
          addedInBatch = true;
        }
      }
      const done = usePreRank && inspectedCandidates >= minInspected && byEvent.size >= targetVerified;
      if (done) {
        preRankTruncated = inspectedCandidates < collected.candidates.size;
        break;
      }
      if (normalized.onProgress && addedInBatch && inspectedCandidates < collected.candidates.size) {
        const partial = await selectBestPostSearchResults(
          byEvent.values(),
          normalized.limit,
          normalized.signal,
          this.execution,
          comparator,
        );
        normalized.onProgress({
          results: partial,
          exhaustive: false,
          scannedPostings: collected.scannedPostings,
          scannedCandidates: collected.candidates.size,
        });
      }
    }
    const results = await selectBestPostSearchResults(
      byEvent.values(),
      normalized.limit,
      normalized.signal,
      this.execution,
      comparator,
    );
    return {
      results,
      exhaustive: expansionExhaustive && collected.exhaustive && !preRankTruncated,
      scannedPostings: collected.scannedPostings,
      scannedCandidates: collected.candidates.size,
    };
  }

  private async selectRuns(
    catalog: PostSearchV5RoutedCatalogLookup,
    terms: readonly string[],
    options: NormalizedOptions,
  ): Promise<SelectedRun[]> {
    const matching = catalog.manifest.runs.flatMap((descriptor, index) =>
      runMatchesFilters(descriptor, options) ? [{ descriptor, index }] : []);
    return await mapWithConcurrency(matching, 4, async ({ descriptor, index }) => {
      throwIfPostSearchAborted(options.signal);
      const run = catalog.runs[index]!;
      const values = await Promise.all(terms.map(async (term) => [
        term,
        await run.getTerm(term),
      ] as const));
      const found = new Map<string, PostSearchV5TermStats>();
      for (const [term, stats] of values) {
        if (!stats) {continue;}
        if (stats.documentFrequency > run.manifest.documentCount) {
          throw new Error('Post-search v5 routed term frequency exceeds its run');
        }
        found.set(term, stats);
      }
      return { index, descriptor, run, terms: found };
    });
  }

  private async prepareCandidate(
    candidate: Candidate,
    query: Query,
    options: NormalizedOptions,
    overlay: PostSearchV5VisibilityOverlay | null,
    fieldNames: ReadonlySet<string>,
  ): Promise<PreparedCandidate | null> {
    const match = await this.execution.run(options.signal, () => {
      const matchedTerms = query.terms.filter((term) => candidate.postings.has(term));
      if (options.operator === 'and' && query.clauses.some((clause) =>
        !candidate.postings.has(clause.exact) && (!clause.stem || !candidate.postings.has(clause.stem)))) {
        return null;
      }
      const matchedPhrases = countMatchedRoutedPhrases(query.phrases, candidate.postings, fieldNames);
      return matchedPhrases === query.phrases.length
        ? { matchedTerms, matchedPhrases }
        : null;
    });
    if (!match) {
      return null;
    }
    const document = await candidate.run.run.getDocument(candidate.id);
    throwIfPostSearchAborted(options.signal);
    if (!document) {throw new Error(`Missing post-search v5 routed document: ${candidate.id}`);}
    return await this.execution.run(options.signal, () => {
      const stored = parseStoredPostSearchDocument(document.value);
      if (!stored || stored.event.id !== candidate.id
        || !eventMatchesFilters(stored.event, options)
        || (overlay && !isPostSearchV5EventVisible(overlay, stored.event))) {
        return null;
      }
      return {
        candidate,
        document,
        event: stored.event,
        matchedTerms: match.matchedTerms,
        matchedPhrases: match.matchedPhrases,
      };
    });
  }

  private async overlay(
    catalog: PostSearchV5RoutedCatalogLookup,
    signal: AbortSignal | null,
  ): Promise<PostSearchV5VisibilityOverlay | null> {
    if (!catalog.overlayRoot || !catalog.manifest.overlay) {return null;}
    const key = nhashEncode(catalog.overlayRoot);
    let pending = this.overlayCache.get(key);
    if (pending) {
      this.overlayCache.delete(key);
      this.overlayCache.set(key, pending);
    } else {
      while (this.overlayCache.size >= OVERLAY_CACHE_LIMIT) {
        this.overlayCache.delete(this.overlayCache.keys().next().value as string);
      }
      const descriptor = catalog.manifest.overlay;
      pending = readPostSearchV5VisibilityOverlay(this.store, catalog.overlayRoot, {
        exactTombstoneCount: descriptor.exactTombstoneCount,
        coordinateStateCount: descriptor.coordinateStateCount,
        addressWinnerCount: descriptor.addressWinnerCount,
        addressDeletionCount: descriptor.addressDeletionCount,
        pageCount: descriptor.pageCount,
        reachableNodeCount: descriptor.reachableNodeCount,
      }).then((result) => result.overlay);
      this.overlayCache.set(key, pending);
      void pending.catch(() => {
        if (this.overlayCache.get(key) === pending) {
          this.overlayCache.delete(key);
        }
      });
    }
    throwIfPostSearchAborted(signal);
    const overlay = await pending;
    throwIfPostSearchAborted(signal);
    return overlay;
  }
}

async function collectCandidates(
  selected: readonly SelectedRun[],
  query: Query,
  frequencies: ReadonlyMap<string, number>,
  options: NormalizedOptions,
  execution: PostSearchExecution,
): Promise<{ candidates: Map<string, Candidate>; exhaustive: boolean; scannedPostings: number }> {
  const candidates = new Map<string, Candidate>();
  let scannedPostings = 0;
  let exhaustive = true;
  const newestFirst = [...selected].sort((left, right) => (
    right.descriptor.until - left.descriptor.until
    || right.descriptor.newestBatchExclusive - left.descriptor.newestBatchExclusive
  ));

  // Scan rarest clauses first so AND queries intersect small posting lists
  // without blowing maxCandidates on high-frequency terms.
  const orderedClauses = [...query.clauses].sort((left, right) => {
    const leftFreq = (frequencies.get(left.exact) ?? 0) + (left.stem ? (frequencies.get(left.stem) ?? 0) : 0);
    const rightFreq = (frequencies.get(right.exact) ?? 0) + (right.stem ? (frequencies.get(right.stem) ?? 0) : 0);
    return leftFreq - rightFreq;
  });

  const intersectOnly = options.operator === 'and' && orderedClauses.length > 1;

  scan: for (let clauseIndex = 0; clauseIndex < orderedClauses.length; clauseIndex += 1) {
    const clause = orderedClauses[clauseIndex]!;
    const clauseTerms = clause.stem ? [clause.exact, clause.stem] : [clause.exact];
    const restricting = intersectOnly && clauseIndex > 0;
    const matchedThisClause = restricting ? new Set<string>() : null;

    const tasks: Array<{ term: string; run: SelectedRun }> = [];
    for (const term of clauseTerms) {
      for (const run of newestFirst) {
        if (run.terms.has(term)) {
          tasks.push({ term, run });
        }
      }
    }
    const fetched = await mapWithConcurrency(tasks, 4, async ({ term, run }) => {
      throwIfPostSearchAborted(options.signal);
      const postings: PostSearchV5Posting[] = [];
      const streamCap = Math.min(options.maxScannedPostings, options.maxCandidates) + 1;
      let skipped = 0;
      let rawScanned = 0;
      let streamTruncated = false;
      for await (const posting of run.run.streamPostings(term)) {
        throwIfPostSearchAborted(options.signal);
        rawScanned += 1;
        if (posting.createdAt !== undefined
          && ((options.since !== null && posting.createdAt < options.since)
            || (options.until !== null && posting.createdAt > options.until))) {
          skipped += 1;
          if (rawScanned >= options.maxScannedPostings) {
            streamTruncated = true;
            break;
          }
          continue;
        }
        postings.push(posting);
        if (postings.length >= streamCap || rawScanned >= options.maxScannedPostings) {
          if (rawScanned >= options.maxScannedPostings && postings.length < streamCap) {
            streamTruncated = true;
          }
          break;
        }
      }
      return { term, run, postings, skipped, streamTruncated };
    });

    for (const { term, run, postings, skipped, streamTruncated } of fetched) {
      if (skipped > 0) {
        if (scannedPostings + skipped > options.maxScannedPostings) {
          scannedPostings = options.maxScannedPostings;
          exhaustive = false;
          break scan;
        }
        scannedPostings += skipped;
      }
      if (streamTruncated) {
        exhaustive = false;
      }
      for (const posting of postings) {
        throwIfPostSearchAborted(options.signal);
        const outcome = await execution.run(options.signal, () => {
          if (scannedPostings >= options.maxScannedPostings) {
            exhaustive = false;
            return 'stop';
          }
          scannedPostings += 1;
          const key = `${run.index}\0${posting.id}`;
          let candidate = candidates.get(key);
          if (!candidate) {
            if (restricting) {
              return 'continue';
            }
            if (candidates.size >= options.maxCandidates) {
              exhaustive = false;
              return 'stop';
            }
            candidate = { id: posting.id, run, postings: new Map() };
            candidates.set(key, candidate);
          }
          candidate.postings.set(term, posting);
          matchedThisClause?.add(key);
          return 'continue';
        });
        if (outcome === 'stop') {
          break scan;
        }
      }
    }

    if (restricting && matchedThisClause) {
      for (const key of candidates.keys()) {
        if (!matchedThisClause.has(key)) {
          candidates.delete(key);
        }
      }
      if (candidates.size === 0) {
        break;
      }
    }
  }
  return { candidates, exhaustive, scannedPostings };
}

function scorePreparedCandidate(
  prepared: PreparedCandidate,
  frequencies: ReadonlyMap<string, number>,
  scoring: ScoringContext,
): PostSearchV5RoutedSearchResult {
  return {
    event: prepared.event,
    score: scoreRoutedCandidate(
      prepared.document,
      prepared.candidate.postings,
      prepared.matchedTerms,
      frequencies,
      scoring,
    ),
    matchedTerms: [...prepared.matchedTerms].sort(compareText),
    matchedPhrases: prepared.matchedPhrases,
  };
}

function allCandidatesHaveTimestamps(candidates: ReadonlyMap<string, Candidate>): boolean {
  if (candidates.size === 0) {return true;}
  for (const candidate of candidates.values()) {
    let found = false;
    for (const posting of candidate.postings.values()) {
      if (posting.createdAt !== undefined) {
        found = true;
        break;
      }
    }
    if (!found) {return false;}
  }
  return true;
}

function runMatchesFilters(
  run: PostSearchV5RoutedCatalogRunDescriptor,
  options: NormalizedOptions,
): boolean {
  return (!options.kinds || run.kinds.some((kind) => options.kinds!.has(kind)))
    && (options.since === null || run.until >= options.since)
    && (options.until === null || run.since <= options.until);
}

function hasSearchFilters(options: NormalizedOptions): boolean {
  return options.authors !== null
    || options.kinds !== null
    || options.since !== null
    || options.until !== null;
}

function eventMatchesFilters(event: RawEvent, options: NormalizedOptions): boolean {
  return (!options.authors || options.authors.has(event.pubkey))
    && (!options.kinds || options.kinds.has(event.kind))
    && (options.since === null || event.created_at >= options.since)
    && (options.until === null || event.created_at <= options.until);
}

function normalizeOptions(options: PostSearchV5RoutedSearchOptions): NormalizedOptions {
  const since = optionalTimestamp(options.since, 'since');
  const until = optionalTimestamp(options.until, 'until');
  if (since !== null && until !== null && since > until) {
    throw new Error('Post-search v5 since must not be later than until');
  }
  return {
    signal: options.signal ?? null,
    limit: boundedInteger(options.limit, DEFAULT_LIMIT, 0, MAX_LIMIT),
    operator: options.operator ?? 'or',
    sort: options.sort === 'latest' ? 'latest' : 'relevance',
    authors: options.authors?.length
      ? new Set(options.authors.map((author) => author.trim().toLowerCase()).filter(Boolean))
      : null,
    kinds: options.kinds?.length ? new Set(options.kinds) : null,
    since,
    until,
    maxScannedPostings: boundedInteger(
      options.maxScannedPostings,
      DEFAULT_MAX_SCANNED_POSTINGS,
      1,
      HARD_MAX_SCANNED_POSTINGS,
    ),
    maxCandidates: boundedInteger(
      options.maxCandidates,
      DEFAULT_MAX_CANDIDATES,
      1,
      HARD_MAX_CANDIDATES,
    ),
    documentConcurrency: boundedInteger(
      options.documentConcurrency,
      DEFAULT_DOCUMENT_CONCURRENCY,
      1,
      MAX_DOCUMENT_CONCURRENCY,
    ),
    onProgress: options.onProgress ?? null,
  };
}

function optionalTimestamp(value: number | undefined, label: string): number | null {
  if (value === undefined) {return null;}
  if (!Number.isSafeInteger(value) || value < 0) {throw new Error(`Invalid post-search v5 ${label}`);}
  return value;
}

function boundedInteger(value: number | undefined, fallback: number, min: number, max: number): number {
  if (value === undefined) {return fallback;}
  if (!Number.isFinite(value)) {throw new Error('Invalid post-search v5 search bound');}
  return Math.max(min, Math.min(max, Math.trunc(value)));
}

async function mapWithConcurrency<T, R>(
  values: readonly T[],
  concurrency: number,
  work: (value: T, index: number) => Promise<R>,
): Promise<R[]> {
  const results = new Array<R>(values.length);
  let cursor = 0;
  await Promise.all(Array.from({ length: Math.min(concurrency, values.length) }, async () => {
    while (cursor < values.length) {
      const index = cursor;
      cursor += 1;
      results[index] = await work(values[index]!, index);
    }
  }));
  return results;
}

function compareLatestResults(
  left: PostSearchV5RoutedSearchResult,
  right: PostSearchV5RoutedSearchResult,
): number {
  return right.event.created_at - left.event.created_at || compareResults(left, right);
}

function compareResults(
  left: PostSearchV5RoutedSearchResult,
  right: PostSearchV5RoutedSearchResult,
): number {
  return right.score - left.score
    || right.matchedPhrases - left.matchedPhrases
    || right.event.created_at - left.event.created_at
    || compareText(left.event.id, right.event.id);
}

function compareText(left: string, right: string): number {
  return left < right ? -1 : left > right ? 1 : 0;
}

function emptyResponse(): PostSearchV5RoutedSearchResponse {
  return { results: [], exhaustive: true, scannedPostings: 0, scannedCandidates: 0 };
}
