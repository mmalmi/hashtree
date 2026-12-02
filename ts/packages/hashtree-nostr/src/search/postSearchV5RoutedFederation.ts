import { nhashEncode, type CID, type Store } from '@hashtree/core';
import { withPostSearchAbortTimeout } from './postSearchAbort.js';
import type { PostSearchExecution } from './postSearchExecution.js';
import {
  buildPublisherResponse,
  type PublisherResponse,
} from './postSearchPublisherResponse.js';
import { PostSearchV5RoutedSearch, type PostSearchV5RoutedSearchResponse } from './postSearchV5RoutedSearch.js';
import {
  openPostSearchV5RoutedCatalog,
  type PostSearchV5RoutedCatalogLookup,
} from './postSearchV5RoutedCatalog.js';

const ROUTED_CATALOG_CACHE_LIMIT = 8;

export interface PostSearchV5RoutedPublisherOptions {
  signal: AbortSignal | null;
  limit: number;
  operator: 'or' | 'and';
  sort: 'relevance' | 'latest';
  authors: ReadonlySet<string> | null;
  kinds: ReadonlySet<number> | null;
  since: number | null;
  until: number | null;
  requestTimeoutMs: number;
}

export class PostSearchV5RoutedFederation {
  private readonly search: PostSearchV5RoutedSearch;
  private readonly catalogs = new Map<string, Promise<PostSearchV5RoutedCatalogLookup>>();

  constructor(store: Store, execution: PostSearchExecution) {
    this.search = new PostSearchV5RoutedSearch(store, execution);
    this.store = store;
  }

  private readonly store: Store;

  async warm(publisherId: string, root: CID): Promise<void> {
    this.assertPublisher(await this.openCatalog(root), publisherId);
  }

  async searchPublisher(
    publisherId: string,
    root: CID,
    query: string,
    options: PostSearchV5RoutedPublisherOptions,
    onProgress: ((response: PublisherResponse) => void) | null = null,
  ): Promise<PublisherResponse> {
    const catalog = await withPostSearchAbortTimeout(
      async () => await this.openCatalog(root),
      options.requestTimeoutMs,
      options.signal,
    );
    this.assertPublisher(catalog, publisherId);
    let lastPartial: PostSearchV5RoutedSearchResponse | null = null;
    try {
      const response = await withPostSearchAbortTimeout(
        async (signal) => await this.search.search(catalog, query, {
          signal,
          limit: options.limit,
          operator: options.operator,
          sort: options.sort,
          authors: options.authors ? [...options.authors] : undefined,
          kinds: options.kinds ? [...options.kinds] : undefined,
          since: options.since ?? undefined,
          until: options.until ?? undefined,
          onProgress: (partial) => {
            lastPartial = partial;
            onProgress?.(toRoutedPublisherResponse(publisherId, partial, false));
          },
        }),
        options.requestTimeoutMs,
        options.signal,
      );
      return toRoutedPublisherResponse(publisherId, response, true);
    } catch (error) {
      if (!options.signal?.aborted && lastPartial !== null && (lastPartial as PostSearchV5RoutedSearchResponse).results.length > 0) {
        return toRoutedPublisherResponse(publisherId, lastPartial, false);
      }
      throw error;
    }
  }

  private async openCatalog(root: CID): Promise<PostSearchV5RoutedCatalogLookup> {
    const key = nhashEncode(root);
    let pending = this.catalogs.get(key);
    if (pending) {
      this.catalogs.delete(key);
      this.catalogs.set(key, pending);
      return await pending;
    }
    while (this.catalogs.size >= ROUTED_CATALOG_CACHE_LIMIT) {
      this.catalogs.delete(this.catalogs.keys().next().value as string);
    }
    pending = openPostSearchV5RoutedCatalog(this.store, root);
    this.catalogs.set(key, pending);
    void pending.catch(() => {
      if (this.catalogs.get(key) === pending) {this.catalogs.delete(key);}
    });
    return await pending;
  }

  private assertPublisher(
    catalog: PostSearchV5RoutedCatalogLookup,
    publisherId: string,
  ): void {
    if (catalog.manifest.publisherId !== publisherId) {
      throw new Error('Catalog publisher identity does not match its pointer');
    }
  }
}

function toRoutedPublisherResponse(
  publisherId: string,
  response: PostSearchV5RoutedSearchResponse,
  complete: boolean,
): PublisherResponse {
  return buildPublisherResponse(publisherId, [{
    response: {
      hits: response.results.map((result) => ({
        event: result.event,
        lexicalScore: result.score,
        matchedTerms: result.matchedTerms,
        matchedPhrases: result.matchedPhrases,
      })),
      exhaustive: complete && response.exhaustive,
    },
    failed: false,
  }], 1, complete);
}
