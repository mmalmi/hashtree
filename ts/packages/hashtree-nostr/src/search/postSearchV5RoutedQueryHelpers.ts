import type { RankedSearchFieldManifest } from '@hashtree/index';
import type { PostSearchV5RoutedCatalogRunDescriptor } from './postSearchV5RoutedCatalog.js';
import type {
  PostSearchV5Posting,
  PostSearchV5StoredDocument,
  PostSearchV5TermStats,
} from '@hashtree/index';
import { stemAndLemmatizeToken } from './postSearchTextEnrichment.js';

const TOKEN_PATTERN = /#([\p{L}\p{N}\p{M}_]+)|[\p{L}\p{N}][\p{L}\p{N}\p{M}]*(?:['’][\p{L}\p{N}\p{M}]+)*/gu;
const QUOTED_PHRASE_PATTERN = /"([^"]*)"/g;

export type RoutedQueryClause = { exact: string; stem: string | null };
export type RoutedQuery = { terms: string[]; clauses: RoutedQueryClause[]; phrases: string[][] };

export type RoutedScoringContext = {
  documentCount: number;
  k1: number;
  fields: Map<string, RankedSearchFieldManifest>;
  fieldNames: Set<string>;
};

export type PreRankCandidateLike = {
  id: string;
  run: { descriptor: PostSearchV5RoutedCatalogRunDescriptor };
  postings: Map<string, PostSearchV5Posting>;
};

export function countMatchedRoutedPhrases(
  phrases: readonly (readonly string[])[],
  postings: ReadonlyMap<string, PostSearchV5Posting>,
  fields: ReadonlySet<string>,
): number {
  return phrases.reduce((matched, phrase) => {
    for (const field of fields) {
      const starts = postings.get(phrase[0]!)?.fields[field]?.positions;
      if (!starts) {continue;}
      const following = phrase.slice(1).map((term) =>
        new Set(postings.get(term)?.fields[field]?.positions ?? []));
      if (starts.some((start) => following.every((positions, offset) =>
        positions.has(start + offset + 1)))) {
        return matched + 1;
      }
    }
    return matched;
  }, 0);
}

export function routedCandidateTimestamp(candidate: PreRankCandidateLike): number {
  for (const posting of candidate.postings.values()) {
    if (posting.createdAt !== undefined) {
      return posting.createdAt;
    }
  }
  return candidate.run.descriptor.until;
}

export function preRankRoutedCandidates<T extends PreRankCandidateLike>(
  candidates: ReadonlyMap<string, T>,
  query: RoutedQuery,
  frequencies: ReadonlyMap<string, number>,
  scoring: RoutedScoringContext,
  operator: 'or' | 'and',
  preferLatest = false,
): T[] {
  const scored: Array<{ candidate: T; score: number; timestamp: number }> = [];
  for (const candidate of candidates.values()) {
    if (operator === 'and' && query.clauses.some((clause) =>
      !candidate.postings.has(clause.exact) && (!clause.stem || !candidate.postings.has(clause.stem)))) {
      continue;
    }
    const matchedPhrases = query.phrases.length > 0
      ? countMatchedRoutedPhrases(query.phrases, candidate.postings, scoring.fieldNames)
      : 0;
    if (matchedPhrases < query.phrases.length) {
      continue;
    }
    let score = matchedPhrases * 12;
    for (const [term, posting] of candidate.postings) {
      const frequency = frequencies.get(term);
      if (frequency === undefined) {continue;}
      let weightedFrequency = 0;
      for (const [fieldName, fieldPosting] of Object.entries(posting.fields)) {
        const field = scoring.fields.get(fieldName);
        if (!field) {continue;}
        weightedFrequency += field.boost * fieldPosting.frequency;
      }
      if (weightedFrequency <= 0) {continue;}
      const boundedFrequency = Math.max(0, Math.min(frequency, scoring.documentCount));
      const idf = Math.log(1 + (scoring.documentCount - boundedFrequency + 0.5)
        / (boundedFrequency + 0.5));
      score += idf * ((scoring.k1 + 1) * weightedFrequency)
        / (scoring.k1 + weightedFrequency);
    }
    scored.push({ candidate, score, timestamp: routedCandidateTimestamp(candidate) });
  }
  scored.sort((left, right) => (
    preferLatest
      ? (right.timestamp - left.timestamp
        || right.score - left.score)
      : (right.score - left.score
        || right.timestamp - left.timestamp)
  ) || (left.candidate.id < right.candidate.id ? -1 : left.candidate.id > right.candidate.id ? 1 : 0));
  return scored.map((item) => item.candidate);
}

export function parseRoutedQuery(text: string, includeStems = false): RoutedQuery {
  const normalized = normalizeRoutedText(text).replace(/[“”]/g, '"');
  const exactTerms: string[] = [];
  const phrases: string[][] = [];
  const seenExact = new Set<string>();
  let cursor = 0;
  QUOTED_PHRASE_PATTERN.lastIndex = 0;
  for (const match of normalized.matchAll(QUOTED_PHRASE_PATTERN)) {
    const start = match.index ?? 0;
    appendUnique(routedQueryTerms(normalized.slice(cursor, start)), exactTerms, seenExact);
    const phrase = routedQueryTerms(match[1] ?? '');
    if (phrase.length > 0) {
      phrases.push(phrase);
      appendUnique(phrase, exactTerms, seenExact);
    }
    cursor = start + match[0].length;
  }
  appendUnique(routedQueryTerms(normalized.slice(cursor)), exactTerms, seenExact);

  const terms: string[] = [];
  const seenAll = new Set<string>();
  const clauses: RoutedQueryClause[] = exactTerms.map((exact) => {
    appendUnique([exact], terms, seenAll);
    if (!includeStems || exact.startsWith('#')) {
      return { exact, stem: null };
    }
    const stemmed = stemAndLemmatizeToken(exact);
    const stem = stemmed && stemmed !== exact && stemmed.length >= 3 ? stemmed : null;
    if (stem) {
      appendUnique([stem], terms, seenAll);
    }
    return { exact, stem };
  });
  return { terms, clauses, phrases };
}

function routedQueryTerms(text: string): string[] {
  TOKEN_PATTERN.lastIndex = 0;
  return [...normalizeRoutedText(text).matchAll(TOKEN_PATTERN)].flatMap((match) => {
    const hashtag = match[1] !== undefined;
    const term = hashtag ? match[1] : match[0];
    return term ? [hashtag ? `#${term}` : term] : [];
  });
}

function normalizeRoutedText(value: string): string {
  return value.normalize('NFKC').toLowerCase().replace(/’/g, "'");
}

function appendUnique(source: readonly string[], target: string[], seen: Set<string>): void {
  for (const term of source) {
    if (!seen.has(term)) {seen.add(term); target.push(term);}
  }
}

export type ScoringRunLike = {
  run: { manifest: { documentCount: number; k1: number; fields: readonly RankedSearchFieldManifest[] } };
  terms: ReadonlyMap<string, PostSearchV5TermStats>;
};

export function scoringForRuns(runs: readonly ScoringRunLike[]): RoutedScoringContext {
  if (runs.length === 0) {
    return { documentCount: 0, k1: 1.2, fields: new Map(), fieldNames: new Set() };
  }
  const first = runs[0]!.run.manifest;
  const fields = new Map(first.fields.map(({ name, boost, lengthNormalization }) => [name, {
    name, boost, lengthNormalization, totalLength: 0, populatedDocumentCount: 0,
  }]));
  let documentCount = 0;
  for (const selected of runs) {
    const manifest = selected.run.manifest;
    if (manifest.k1 !== first.k1 || !sameFieldSchema(manifest.fields, first.fields)) {
      throw new Error('Post-search v5 routed runs use incompatible scoring schemas');
    }
    documentCount += manifest.documentCount;
    for (const field of manifest.fields) {
      const total = fields.get(field.name)!;
      total.totalLength += field.totalLength;
      total.populatedDocumentCount += field.populatedDocumentCount;
    }
  }
  return { documentCount, k1: first.k1, fields, fieldNames: new Set(fields.keys()) };
}

export function globalTermFrequencies(
  runs: readonly Pick<ScoringRunLike, 'terms'>[],
  terms: readonly string[],
): Map<string, number> {
  const frequencies = new Map<string, number>();
  for (const term of terms) {
    const count = runs.reduce((sum, run) => sum + (run.terms.get(term)?.documentFrequency ?? 0), 0);
    if (count > 0) {frequencies.set(term, count);}
  }
  return frequencies;
}

export function scoreRoutedCandidate(
  document: PostSearchV5StoredDocument,
  postings: ReadonlyMap<string, PostSearchV5Posting>,
  matchedTerms: readonly string[],
  frequencies: ReadonlyMap<string, number>,
  scoring: RoutedScoringContext,
): number {
  let score = 0;
  for (const term of matchedTerms) {
    const posting = postings.get(term);
    const frequency = frequencies.get(term);
    if (!posting || frequency === undefined) {continue;}
    let weightedFrequency = 0;
    for (const [fieldName, fieldPosting] of Object.entries(posting.fields)) {
      const field = scoring.fields.get(fieldName);
      if (!field) {continue;}
      const average = field.populatedDocumentCount > 0
        ? field.totalLength / field.populatedDocumentCount
        : 0;
      const length = document.lengths[fieldName] ?? 0;
      const normalization = average > 0
        ? (1 - field.lengthNormalization) + field.lengthNormalization * (length / average)
        : 1;
      weightedFrequency += field.boost * fieldPosting.frequency / Math.max(normalization, 1e-12);
    }
    if (weightedFrequency <= 0) {continue;}
    const boundedFrequency = Math.max(0, Math.min(frequency, scoring.documentCount));
    const idf = Math.log(1 + (scoring.documentCount - boundedFrequency + 0.5)
      / (boundedFrequency + 0.5));
    score += idf * ((scoring.k1 + 1) * weightedFrequency)
      / (scoring.k1 + weightedFrequency);
  }
  return score;
}

function sameFieldSchema(
  left: readonly RankedSearchFieldManifest[],
  right: readonly RankedSearchFieldManifest[],
): boolean {
  return left.length === right.length && left.every((field, index) => {
    const other = right[index];
    return other?.name === field.name && other.boost === field.boost
      && other.lengthNormalization === field.lengthNormalization;
  });
}
