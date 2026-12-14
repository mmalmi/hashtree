import { toHex, type CID, type Hash, type Store } from '@hashtree/core';
import {
  HASHTREE_ROOT_KIND,
  parseHashtreeRootEvent,
} from '@hashtree/nostr';
import {
  SOURCE_PRIORITY_LOCAL_INDEX,
  verifyNostrEvent,
  type NostrEvent,
  type NostrFilter,
  type QueryEvent,
  type QueryOptions,
  type QueryReport,
  type RuntimeSource,
} from 'nostr-pubsub';
import { HashtreeNostrEventReader } from './reader.js';
import type { HashtreeNostrRootEntry } from './types.js';

export const DEFAULT_EVENT_INDEX_NAME = 'nostr-event-index';
export const DEFAULT_PUBLIC_EVENT_INDEX_AUTHOR =
  '2431b9cfad1ed9d0e5fb6204931784fab5eb7e77110e29c07a243e772cd34041';
export const DEFAULT_EVENT_INDEX_SOURCE_ID = 'hashtree-index';

const PRIVATE_OR_DISCOVERY_KINDS = new Set([4, 13, 14, 1059, 1060, 37195]);
const ROOT_KINDS = new Set([HASHTREE_ROOT_KIND, 30078]);
const DEFAULT_MAX_CACHE_BLOCKS = 512;
const DEFAULT_MAX_PARTITIONS = 8;
const DEFAULT_QUERY_TIMEOUT_MS = 4_000;
const DEFAULT_ARCHIVE_ROOT_TIMEOUT_MS = 4_000;

interface RootRecord {
  partitionId: string;
  author: string;
  dTag: string;
  root: CID;
  eventId: string;
  createdAt: number;
}

export interface HashtreeEventIndexSourceOptions {
  /** Block store used to read index B-tree & event blobs (e.g. worker store / P2P + Blossom store). */
  store: Store;
  /** Source id registered on NostrRuntime / RelayWorkerClient (default `'hashtree-index'`). */
  sourceId?: string;
  /** Root name prefix (default `'nostr-event-index'`). */
  indexName?: string;
  /** Maximum blocks held in the in-memory LRU cache (default 512). */
  maxCacheBlocks?: number;
  /** Maximum distinct partitions queried per request (default 8). */
  maxPartitions?: number;
  /** Maximum query wall-clock budget in ms (default 4000). */
  queryTimeoutMs?: number;
  /**
   * Optional lazy public archive root loader. Invoked at most once per miss when
   * `shouldUsePublicArchive()` returns true — never on startup and never in P2P-only mode.
   */
  shouldUsePublicArchive?: () => boolean;
  resolvePublicArchiveRoot?: (signal?: AbortSignal) => Promise<NostrEvent | null>;
  publicArchiveAuthor?: string;
  archiveRootTimeoutMs?: number;
}

export interface HashtreeEventIndexSource extends RuntimeSource {
  /** Passively ingest a kind 30064/30078 `nostr-event-index` root event (e.g. from FIPS pubsub). */
  observeRootEvent(event: NostrEvent): boolean;
  /** Inspect currently known index partitions. */
  listPartitions(): HashtreeNostrRootEntry[];
  /** Clear cached blocks and discovered roots. */
  clear(): void;
}

function createBoundedBlockStore(inner: Store, maxBlocks: number): { store: Store; clear(): void } {
  const cache = new Map<string, Uint8Array>();
  const inFlight = new Map<string, Promise<Uint8Array | null>>();

  const touch = (key: string, value: Uint8Array): void => {
    cache.delete(key);
    cache.set(key, value);
    while (cache.size > maxBlocks) {
      const oldest = cache.keys().next().value;
      if (oldest === undefined) break;
      cache.delete(oldest);
    }
  };

  const store: Store = {
    async put(hash: Hash, data: Uint8Array): Promise<boolean> {
      const stored = await inner.put(hash, data);
      if (stored) touch(toHex(hash), data.slice());
      return stored;
    },
    async get(hash: Hash): Promise<Uint8Array | null> {
      const key = toHex(hash);
      const cached = cache.get(key);
      if (cached) {
        touch(key, cached);
        return cached;
      }
      const existing = inFlight.get(key);
      if (existing) return existing;
      const load = Promise.resolve(inner.get(hash))
        .then((bytes) => {
          if (bytes) touch(key, bytes);
          return bytes;
        })
        .finally(() => {
          if (inFlight.get(key) === load) inFlight.delete(key);
        });
      inFlight.set(key, load);
      return load;
    },
    async has(hash: Hash): Promise<boolean> {
      return cache.has(toHex(hash)) || inner.has(hash);
    },
    async delete(hash: Hash): Promise<boolean> {
      cache.delete(toHex(hash));
      return inner.delete(hash);
    },
  };

  return {
    store,
    clear() {
      cache.clear();
      inFlight.clear();
    },
  };
}

function isSupportedFilter(filter: NostrFilter, indexName: string): boolean {
  if (!filter || typeof filter !== 'object') return false;
  if (typeof filter.search === 'string' && filter.search.trim().length > 0) return false;
  if (filter.kinds?.some((kind) => PRIVATE_OR_DISCOVERY_KINDS.has(kind) || (kind >= 20000 && kind < 30000))) {
    return false;
  }
  const hasRootKinds = Boolean(filter.kinds?.length && filter.kinds.every((kind) => ROOT_KINDS.has(kind)));
  const dValues = filter['#d'];
  const lValues = filter['#l'];
  if (
    hasRootKinds
    && (dValues?.some((v) => v === indexName || v.startsWith(`${indexName}/`))
      || lValues?.includes(indexName))
  ) {
    return false;
  }
  const hasConstraint =
    Boolean(filter.ids?.length)
    || Boolean(filter.authors?.length)
    || Boolean(filter.kinds?.length)
    || Object.entries(filter).some(([key, value]) => key.startsWith('#') && Array.isArray(value) && value.length > 0);
  return hasConstraint;
}

/**
 * Reusable, bounded, relay-free and Blossom-free `RuntimeSource` backed by signed
 * `nostr-event-index` Hashtree B-trees (`NostrEventStore`).
 */
export function createHashtreeEventIndexSource(
  options: HashtreeEventIndexSourceOptions,
): HashtreeEventIndexSource {
  const sourceId = options.sourceId ?? DEFAULT_EVENT_INDEX_SOURCE_ID;
  const indexName = options.indexName ?? DEFAULT_EVENT_INDEX_NAME;
  const maxPartitions = Math.max(1, options.maxPartitions ?? DEFAULT_MAX_PARTITIONS);
  const queryTimeoutMs = Math.max(250, options.queryTimeoutMs ?? DEFAULT_QUERY_TIMEOUT_MS);
  const archiveAuthor = options.publicArchiveAuthor ?? DEFAULT_PUBLIC_EVENT_INDEX_AUTHOR;
  const archiveRootTimeoutMs = Math.max(250, options.archiveRootTimeoutMs ?? DEFAULT_ARCHIVE_ROOT_TIMEOUT_MS);

  const bounded = createBoundedBlockStore(
    options.store,
    Math.max(16, options.maxCacheBlocks ?? DEFAULT_MAX_CACHE_BLOCKS),
  );
  const partitions = new Map<string, RootRecord>();
  let archiveLookupInFlight: Promise<void> | null = null;
  let archiveResolvedAt = 0;

  const observeRootEvent = (raw: NostrEvent): boolean => {
    if (!ROOT_KINDS.has(raw.kind)) return false;
    const dTag = raw.tags.find((tag) => tag[0] === 'd')?.[1];
    if (dTag !== indexName && !dTag?.startsWith(`${indexName}/`)) return false;
    let event: NostrEvent;
    try {
      event = verifyNostrEvent(raw);
    } catch {
      return false;
    }
    const parsed = parseHashtreeRootEvent(event);
    if (!parsed || parsed.visibility !== 'public') return false;
    const partitionId = `${event.pubkey}/${dTag}`;
    const current = partitions.get(partitionId);
    if (
      current
      && (current.createdAt > event.created_at
        || (current.createdAt === event.created_at && current.eventId <= event.id))
    ) {
      return false;
    }
    partitions.delete(partitionId);
    partitions.set(partitionId, {
      partitionId,
      author: event.pubkey,
      dTag,
      root: parsed.rootCid,
      eventId: event.id,
      createdAt: event.created_at,
    });
    while (partitions.size > maxPartitions * 4) {
      const oldest = partitions.keys().next().value;
      if (oldest === undefined) break;
      partitions.delete(oldest);
    }
    return true;
  };

  const ensurePublicArchive = async (signal?: AbortSignal): Promise<void> => {
    if (!options.shouldUsePublicArchive?.() || !options.resolvePublicArchiveRoot) return;
    const archiveKey = `${archiveAuthor}/${indexName}`;
    if (partitions.has(archiveKey) && Date.now() - archiveResolvedAt < 5 * 60_000) return;
    if (!archiveLookupInFlight) {
      const controller = new AbortController();
      const timer = setTimeout(() => controller.abort(), archiveRootTimeoutMs);
      const onOuterAbort = () => controller.abort();
      signal?.addEventListener('abort', onOuterAbort, { once: true });
      archiveLookupInFlight = options.resolvePublicArchiveRoot(controller.signal)
        .then((event) => {
          if (event && observeRootEvent(event)) archiveResolvedAt = Date.now();
        })
        .catch(() => undefined)
        .finally(() => {
          clearTimeout(timer);
          signal?.removeEventListener('abort', onOuterAbort);
          archiveLookupInFlight = null;
        });
    }
    await archiveLookupInFlight;
  };

  const listPartitions = (): HashtreeNostrRootEntry[] => {
    const entries = [...partitions.values()]
      .sort((a, b) => b.createdAt - a.createdAt)
      .slice(0, maxPartitions)
      .map((record) => ({ partitionId: record.partitionId, root: record.root }));
    return entries;
  };

  const reader = new HashtreeNostrEventReader({
    sourceId,
    store: bounded.store,
    maxConcurrentPartitions: Math.min(4, maxPartitions),
    roots: {
      snapshot: async () => listPartitions(),
    },
  });

  return {
    id: sourceId,
    durable: true,
    observeRootEvent,
    listPartitions,
    clear() {
      partitions.clear();
      bounded.clear();
      archiveResolvedAt = 0;
    },
    supports(filters: NostrFilter[]): boolean {
      return filters.some((filter) => isSupportedFilter(filter, indexName));
    },
    async query(filters: NostrFilter[], queryOptions: QueryOptions = {}): Promise<QueryReport> {
      const supported = filters.filter((filter) => isSupportedFilter(filter, indexName));
      if (supported.length === 0) return { events: [], complete: false };
      if (partitions.size === 0) await ensurePublicArchive(queryOptions.signal);
      if (partitions.size === 0) return { events: [], complete: false };

      const deadline = Math.min(queryOptions.deadline ?? Infinity, Date.now() + queryTimeoutMs);
      const controller = new AbortController();
      const remainingMs = Math.max(1, deadline - Date.now());
      const timer = setTimeout(() => controller.abort(), remainingMs);
      const onOuterAbort = () => controller.abort();
      queryOptions.signal?.addEventListener('abort', onOuterAbort, { once: true });
      try {
        const report = await reader.query(supported, {
          ...queryOptions,
          deadline,
          signal: controller.signal,
        });
        const verified: QueryEvent[] = [];
        const seen = new Set<string>();
        for (const item of report.events) {
          if (seen.has(item.event.id)) continue;
          try {
            const event = verifyNostrEvent(item.event);
            seen.add(event.id);
            verified.push({
              event,
              source: item.source,
              priority: item.priority ?? SOURCE_PRIORITY_LOCAL_INDEX,
            });
          } catch {
            // Drop any event with invalid signature.
          }
        }
        return { events: verified, complete: false };
      } catch {
        return { events: [], complete: false };
      } finally {
        clearTimeout(timer);
        queryOptions.signal?.removeEventListener('abort', onOuterAbort);
      }
    },
  };
}
