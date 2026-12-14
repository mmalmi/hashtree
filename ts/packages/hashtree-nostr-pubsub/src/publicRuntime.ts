import { BlossomStore, type Store } from '@hashtree/core';
import { DEFAULT_RELAYS, HASHTREE_ROOT_KIND, parseHashtreeRootEvent } from '@hashtree/nostr';
import { createNostrRuntime as createRuntime, type NostrRuntime, type NostrRuntimeOptions, type RuntimeSource } from 'nostr-pubsub';
import type { Filter } from 'nostr-tools/filter';
import type { Event } from 'nostr-tools/pure';
import { isSearchFilter, validateHashtreeNostrFilters } from './filterQuery.js';
import { HashtreeNostrEventReader } from './reader.js';
import type { HashtreeNostrRootEntry } from './types.js';

const INDEX_NAME = 'nostr-event-index';
const SEARCH_INDEX_NAME = 'nostr-post-search';
const SEARCH_INDEX_LABEL = 'iris-social-post-search';
const ARCHIVE_AUTHOR = '2431b9cfad1ed9d0e5fb6204931784fab5eb7e77110e29c07a243e772cd34041';
const SOURCE = 'hashtree-index';
const DEFAULT_PARTITION = `${ARCHIVE_AUTHOR}/${INDEX_NAME}`;
const DEFAULT_SEARCH_PARTITION = `${ARCHIVE_AUTHOR}/${SEARCH_INDEX_NAME}`;
const ROOT_DEADLINE_MS = 5000;
const ROOT_SETTLE_GRACE_MS = 300;

export interface PublicNostrRuntimeOptions extends NostrRuntimeOptions {
  /** Optional shared block cache or transport for public index blocks. */
  indexStore?: Store;
  /** Include these publishers' labelled event/search index partitions alongside the default archive. */
  additionalIndexAuthors?: readonly string[];
}

/** Normal public reads combine the live relays and the default signed Hashtree event + NIP-50 search indexes. */
export function createNostrRuntime({
  indexStore, additionalIndexAuthors = [], relays = DEFAULT_RELAYS, ...options
}: PublicNostrRuntimeOptions = {}): NostrRuntime {
  if (options.sources?.some(source => source.id === SOURCE)) return createRuntime({ ...options, relays });
  if (additionalIndexAuthors.some(author => !/^[0-9a-f]{64}$/.test(author))) {
    throw new TypeError('Expected a hex index author');
  }

  const eventRoots = new PublicIndexRoots(INDEX_NAME, INDEX_NAME, additionalIndexAuthors);
  const searchRoots = new PublicIndexRoots(SEARCH_INDEX_NAME, SEARCH_INDEX_LABEL, additionalIndexAuthors);
  const reader = new HashtreeNostrEventReader({
    sourceId: SOURCE,
    roots: { snapshot: () => eventRoots.snapshot(runtime) },
    searchRoots: { snapshot: () => searchRoots.snapshot(runtime) },
    store: indexStore ?? new BlossomStore({ servers: ['https://cdn.iris.to', 'https://blossom.primal.net'] }),
  });
  const source: RuntimeSource = {
    id: SOURCE, durable: true,
    supports(filters) {
      return filters.some(supportsIndexFilter);
    },
    async query(filters, options) {
      const supported = filters.filter(supportsIndexFilter);
      const report = await reader.query(supported, options);
      const needsEventDefault = supported.length === 0 || supported.some(filter => !isSearchFilter(filter));
      const needsSearchDefault = supported.some(isSearchFilter);
      const foundEvent = !needsEventDefault || report.partitions.some(partition => partition.partitionId === DEFAULT_PARTITION);
      const foundSearch = !needsSearchDefault || report.partitions.some(partition => partition.partitionId === DEFAULT_SEARCH_PARTITION);
      return { events: report.events, complete: report.complete && foundEvent && foundSearch };
    },
  };
  const runtime = createRuntime({ ...options, relays, sources: [...(options.sources ?? []), source] });
  return runtime;
}

const PRIVATE_OR_DISCOVERY_KINDS = new Set([4, 13, 14, 1059, 1060, 37195]);
const ROOT_KINDS = new Set([HASHTREE_ROOT_KIND, 30078]);
const INDEX_NAMES = new Set([INDEX_NAME, SEARCH_INDEX_NAME]);

function isRecursiveIndexRootFilter(filter: Filter): boolean {
  if (!filter.kinds?.length || !filter.kinds.every((kind) => ROOT_KINDS.has(kind))) return false;
  const dValues = filter['#d'];
  const lValues = filter['#l'];
  if (dValues?.some((value) => INDEX_NAMES.has(value) || value.startsWith(`${INDEX_NAME}/`) || value.startsWith(`${SEARCH_INDEX_NAME}/`))) {
    return true;
  }
  return Boolean(lValues?.some((value) => value === INDEX_NAME || value === SEARCH_INDEX_LABEL));
}

function supportsIndexFilter(filter: Filter): boolean {
  if (isRecursiveIndexRootFilter(filter)) return false;
  if (filter.kinds?.some((kind) => PRIVATE_OR_DISCOVERY_KINDS.has(kind) || (kind >= 20000 && kind < 30000))) {
    return false;
  }
  try {
    validateHashtreeNostrFilters([filter], { allowSearch: true });
    return true;
  } catch {
    return false;
  }
}

class PublicIndexRoots {
  private readonly filters: Filter[];
  private readonly defaultPartition: string;
  private readonly latest = new Map<string, { id: string; created_at: number; entry?: HashtreeNostrRootEntry }>();
  private ready?: Promise<void>;

  constructor(
    private readonly indexName: string,
    label: string,
    authors: readonly string[],
  ) {
    this.defaultPartition = `${ARCHIVE_AUTHOR}/${indexName}`;
    this.filters = [{ kinds: [HASHTREE_ROOT_KIND], authors: [ARCHIVE_AUTHOR], '#d': [indexName] }];
    if (authors.length) {
      this.filters.push({ kinds: [HASHTREE_ROOT_KIND], authors: [...new Set(authors)], '#l': [label] });
    }
  }

  async snapshot(runtime: NostrRuntime): Promise<HashtreeNostrRootEntry[]> {
    // All callers share one live subscription, so later roots still reach the next read.
    // Some relays never send EOSE: settle once all relays but one answered, plus a grace.
    this.ready ??= new Promise<void>(resolve => {
      const settle = { sources: Math.max(1, runtime.getRelayStats().length - 1), graceMs: ROOT_SETTLE_GRACE_MS };
      runtime.subscribe(this.filters, {
        onEvent: event => {
          this.update(event);
          if (this.filters.length === 1 && this.latest.get(this.defaultPartition)?.entry) resolve();
        },
        onEose: () => resolve(),
      }, { isolated: true, localEcho: false, deadline: Date.now() + ROOT_DEADLINE_MS, settle });
    }).catch(error => {
      this.ready = undefined;
      throw error;
    });
    await this.ready;
    const entries = Array.from(this.latest.values()).flatMap(({ entry }) => entry ? [entry] : []);
    if (!entries.length) throw new Error(`Public ${this.indexName} root unavailable`);
    return entries;
  }

  private update(event: Event): void {
    const name = event.tags.find(tag => tag[0] === 'd')?.[1];
    if (name !== this.indexName && !name?.startsWith(`${this.indexName}/`)) return;
    const partitionId = `${event.pubkey}/${name}`;
    const old = this.latest.get(partitionId);
    if (old && (old.created_at > event.created_at || (old.created_at === event.created_at && old.id <= event.id))) return;
    const parsed = parseHashtreeRootEvent(event);
    const entry = parsed?.visibility === 'public' ? { partitionId, root: parsed.rootCid } : undefined;
    this.latest.set(partitionId, { id: event.id, created_at: event.created_at, entry });
  }
}
