import { nhashEncode, type CID, type Store } from '@hashtree/core';
import {
  openPostSearchV5RoutedCatalog,
  PostSearchV5RoutedSearch,
  type PostSearchV5RoutedCatalogLookup,
  type PostSearchV5RoutedSearchResponse,
  type StoredNostrEvent,
} from '@hashtree/nostr';
import { compileNostrFilter, matchCompiledFilter } from 'nostr-pubsub/filter';
import { stripSearchFromFilter, type NostrFilter } from './nostrTypes.js';
import { minimumDefined } from './filterQuery.js';
import { GuardedReplicaStore } from './guardedStore.js';

const ROUTED_CATALOG_CACHE_LIMIT = 16;
const DEFAULT_SEARCH_LIMIT = 20;
const MAX_ROUTED_SEARCH_LIMIT = 100;
const STRICT_AND_TARGET_MIN = 8;

const catalogCaches = new WeakMap<Store, Map<string, Promise<PostSearchV5RoutedCatalogLookup>>>();

export interface ParsedNip50Search {
  lexicalQuery: string;
  sort: 'relevance' | 'latest';
  operator?: 'and' | 'or';
}

export interface RoutedSearchFilterResult {
  events: StoredNostrEvent[];
  scores: Map<string, number>;
  sort: 'relevance' | 'latest';
}

/**
 * Parse optional NIP-50 `key:value` extensions (`sort:latest`, `sort:relevance`,
 * `operator:and`, `operator:or`) out of `filter.search`, leaving normal search
 * text, `#hashtags`, and quoted phrases untouched.
 */
export function parseNip50SearchQuery(raw: string): ParsedNip50Search | null {
  let sort: 'relevance' | 'latest' = 'relevance';
  let operator: 'and' | 'or' | undefined;
  const kept: string[] = [];
  let inQuotes = false;

  for (const token of raw.trim().split(/\s+/)) {
    if (!token) continue;
    const quoteCount = (token.match(/"/g) ?? []).length;
    if (!inQuotes && quoteCount === 0) {
      const lower = token.toLowerCase();
      if (lower === 'sort:latest' || lower === 'sort:newest') {
        sort = 'latest';
        continue;
      }
      if (lower === 'sort:relevance' || lower === 'sort:top') {
        sort = 'relevance';
        continue;
      }
      if (lower === 'operator:and') {
        operator = 'and';
        continue;
      }
      if (lower === 'operator:or') {
        operator = 'or';
        continue;
      }
    }
    if (quoteCount % 2 === 1) {
      inQuotes = !inQuotes;
    }
    kept.push(token);
  }

  const lexicalQuery = kept.join(' ').trim();
  if (!lexicalQuery) return null;
  return { lexicalQuery, sort, operator };
}

/**
 * Answer one standard NIP-50 `NostrFilter` (with non-empty `filter.search`)
 * against a routed BM25 search catalog.
 *
 * Signature verification is deferred to `HashtreeNostrEventReader`'s authoritative
 * batch verifier so each returned event is verified once with full deadline/abort handling.
 */
export async function queryRoutedSearchCatalog(
  store: Store,
  root: CID,
  filter: NostrFilter,
  globalLimit: number | undefined,
  signal?: AbortSignal,
): Promise<RoutedSearchFilterResult> {
  const effectiveLimit = minimumDefined(globalLimit, filter.limit) ?? DEFAULT_SEARCH_LIMIT;
  if (effectiveLimit <= 0 || typeof filter.search !== 'string') {
    return { events: [], scores: new Map(), sort: 'relevance' };
  }
  if (filter.since !== undefined && filter.until !== undefined && filter.since > filter.until) {
    return { events: [], scores: new Map(), sort: 'relevance' };
  }

  const parsed = parseNip50SearchQuery(filter.search);
  if (!parsed) {
    return { events: [], scores: new Map(), sort: 'relevance' };
  }

  const catalog = await openCachedCatalog(store, root);
  const hasPostFilters = Boolean(filter.ids?.length)
    || Object.keys(filter).some((key) => key.startsWith('#'));
  const searchLimit = Math.min(
    MAX_ROUTED_SEARCH_LIMIT,
    hasPostFilters ? Math.max(effectiveLimit * 4, 40) : effectiveLimit,
  );

  const searcher = new PostSearchV5RoutedSearch(store, {
    // Verification is performed once by HashtreeNostrEventReader's batch verifier.
    verifyEvents: async (events: readonly StoredNostrEvent[]) => events.map(() => true),
  });

  const baseOptions = {
    limit: searchLimit,
    sort: parsed.sort,
    signal,
    ...(filter.kinds?.length ? { kinds: [...filter.kinds] } : {}),
    ...(filter.authors?.length ? { authors: [...filter.authors] } : {}),
    ...(filter.since !== undefined ? { since: filter.since } : {}),
    ...(filter.until !== undefined ? { until: filter.until } : {}),
  };

  let response: PostSearchV5RoutedSearchResponse;
  const tokenCount = parsed.lexicalQuery.split(/\s+/).filter(Boolean).length;
  if (parsed.operator === undefined && tokenCount >= 2 && tokenCount <= 6) {
    const strict = await searcher.search(catalog, parsed.lexicalQuery, {
      ...baseOptions,
      operator: 'and',
    });
    const target = Math.min(searchLimit, STRICT_AND_TARGET_MIN);
    if (strict.results.length >= target || signal?.aborted) {
      response = strict;
    } else {
      const broad = await searcher.search(catalog, parsed.lexicalQuery, {
        ...baseOptions,
        operator: 'or',
      });
      response = mergeStrictAndBroadResponses(strict, broad, searchLimit, parsed.sort);
    }
  } else {
    response = await searcher.search(catalog, parsed.lexicalQuery, {
      ...baseOptions,
      ...(parsed.operator ? { operator: parsed.operator } : {}),
    });
  }

  const compiledFilter = compileNostrFilter(stripSearchFromFilter(filter));
  const events: StoredNostrEvent[] = [];
  const scores = new Map<string, number>();

  for (const hit of response.results) {
    if (!matchCompiledFilter(compiledFilter, hit.event)) continue;
    if (scores.has(hit.event.id)) continue;
    events.push(hit.event);
    scores.set(hit.event.id, hit.score);
    if (events.length >= effectiveLimit) break;
  }

  return { events, scores, sort: parsed.sort };
}

async function openCachedCatalog(
  store: Store,
  root: CID,
): Promise<PostSearchV5RoutedCatalogLookup> {
  const guarded = store instanceof GuardedReplicaStore ? store : null;
  const cacheStore = guarded ? guarded.underlyingStore : store;
  let cache = catalogCaches.get(cacheStore);
  if (!cache) {
    cache = new Map();
    catalogCaches.set(cacheStore, cache);
  }
  const key = nhashEncode(root);
  const existing = cache.get(key);
  if (existing) {
    cache.delete(key);
    cache.set(key, existing);
    try {
      return await (guarded ? guarded.waitFor(existing) : existing);
    } catch (error) {
      // If another caller's cancellation aborted the shared open, retry with our own store.
      if (!guarded || guarded.isCancelled()) {
        throw error;
      }
    }
  }
  while (cache.size >= ROUTED_CATALOG_CACHE_LIMIT) {
    const oldest = cache.keys().next().value;
    if (oldest === undefined) break;
    cache.delete(oldest);
  }
  const pending = openPostSearchV5RoutedCatalog(store, root);
  cache.set(key, pending);
  void pending.catch(() => {
    if (cache.get(key) === pending) cache.delete(key);
  });
  return await pending;
}

function mergeStrictAndBroadResponses(
  strict: PostSearchV5RoutedSearchResponse,
  broad: PostSearchV5RoutedSearchResponse,
  limit: number,
  sort: 'relevance' | 'latest',
): PostSearchV5RoutedSearchResponse {
  const merged = [...strict.results];
  const seen = new Set(strict.results.map((item) => item.event.id));
  for (const item of broad.results) {
    if (merged.length >= limit) break;
    if (!seen.has(item.event.id)) {
      seen.add(item.event.id);
      merged.push(item);
    }
  }
  if (sort === 'latest') {
    merged.sort((left, right) => right.event.created_at - left.event.created_at
      || left.event.id.localeCompare(right.event.id));
  }
  return {
    ...broad,
    results: merged,
    exhaustive: strict.exhaustive && broad.exhaustive,
  };
}
