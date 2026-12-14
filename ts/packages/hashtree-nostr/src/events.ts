import {
  CollectionSource,
  serializeCollectionManifestMetadata,
  type CollectionManifest,
} from '@hashtree/collection';
import { HashTree, LinkType, type CID, type Store, toHex, sha256 } from '@hashtree/core';
import { BTree } from '@hashtree/index';
import {
  decodeStoredNostrEventMsgpack,
  encodeStoredNostrEventMsgpack,
  NOSTR_EVENT_ENVELOPE_VERSION,
} from './eventCodec.js';
import {
  COLLECTION_MANIFEST_METADATA_FILE,
  collectionManifestToNostrEventManifest,
  createNostrEventCollectionWriter,
  DEFAULT_NOSTR_EVENT_COLLECTION_SOURCE_ID,
  nostrEventCollectionManifestMetadata,
  nostrEventManifestToCollectionManifest,
} from './eventCollection.js';
import {
  buildTimeRangeBounds,
  queryTimeOrderedRangePlan,
} from './eventQueryRange.js';
import {
  compareEvents,
  compareReplaceableEvents,
  createdAtFromIndexKey,
  getDTag,
  isParameterizedReplaceableKind,
  isReplaceableKind,
  MANIFEST_BY_AUTHOR_KIND_TIME,
  MANIFEST_BY_AUTHOR_TIME,
  MANIFEST_BY_ID,
  MANIFEST_BY_KIND_TIME,
  MANIFEST_BY_KIND_TIME_AUTHOR,
  MANIFEST_BY_TAG,
  MANIFEST_BY_TIME,
  MANIFEST_PARAMETERIZED_REPLACEABLE,
  MANIFEST_REPLACEABLE,
  normalizeTagName,
  normalizeTagValue,
  padKind,
  parameterizedReplaceableKey,
  replaceableKey,
  retainLatestReplaceableEvents,
  tagPrefix,
} from './eventKeys.js';
import { validateEventShape, validateHex64, validateKind } from './eventValidation.js';

export {
  decodeStoredNostrEventMsgpack,
  encodeStoredNostrEventMsgpack,
  NOSTR_EVENT_ENVELOPE_VERSION,
};

export interface StoredNostrEvent {
  id: string;
  pubkey: string;
  created_at: number;
  kind: number;
  tags: string[][];
  content: string;
  sig: string;
}

export interface NostrEventManifest {
  byId: CID | null;
  byAuthorTime: CID | null;
  byAuthorKindTime: CID | null;
  byKindTime: CID | null;
  byKindTimeAuthor: CID | null;
  byTime: CID | null;
  byTag: CID | null;
  replaceable: CID | null;
  parameterizedReplaceable: CID | null;
}

export interface ListEventsOptions {
  limit?: number;
  since?: number;
  until?: number;
  /** Throw when a selected event blob is missing or unreadable instead of skipping it. */
  strict?: boolean;
  /** Max concurrent B-tree / blob reads during query execution. Default: 16. */
  concurrency?: number;
  /** Max concurrent B-tree directory reads per range prefix once past leaf 0. */
  maxParallel?: number;
  /** Optional abort signal cancelling index traversal and event blob reads. */
  signal?: AbortSignal;
}

export type NostrEventQueryValue<T> = T | readonly T[];

export interface NostrEventQuery {
  ids?: NostrEventQueryValue<string>;
  authors?: NostrEventQueryValue<string>;
  kinds?: NostrEventQueryValue<number>;
  tags?: Record<string, NostrEventQueryValue<string>>;
}

interface NormalizedNostrEventQuery {
  ids: string[];
  authors: string[];
  kinds: number[];
  tags: Map<string, string[]>;
}

interface NostrEventQueryPlan {
  type: 'ids' | 'replaceable' | 'index';
  indexName?: string;
  prefixes: string[];
  keys?: string[];
}

const MAX_AUTHOR_KIND_PREFIXES = 64;
const DEFAULT_POINT_LOOKUP_CONCURRENCY = 16;

const EMPTY_NOSTR_EVENT_QUERY: NormalizedNostrEventQuery = {
  ids: [],
  authors: [],
  kinds: [],
  tags: new Map(),
};

function normalizeQueryValues<T>(value: NostrEventQueryValue<T> | undefined): T[] {
  if (value === undefined) {
    return [];
  }

  if (Array.isArray(value)) {
    return [...value];
  }

  const scalarValue = value as T;
  return [scalarValue];
}

function dedupeValues<T>(values: T[]): T[] {
  return [...new Set(values)];
}

function normalizeNostrEventQuery(query: NostrEventQuery = {}): NormalizedNostrEventQuery {
  const ids = dedupeValues(normalizeQueryValues(query.ids).map((value) => validateHex64(value, 'event id')));
  const authors = dedupeValues(normalizeQueryValues(query.authors).map((value) => validateHex64(value, 'pubkey')));
  const kinds = dedupeValues(normalizeQueryValues(query.kinds).map((value) => validateKind(value)));
  const tags = new Map<string, string[]>();

  for (const [rawTagName, rawTagValues] of Object.entries(query.tags ?? {})) {
    const tagName = normalizeTagName(rawTagName);
    const tagValues = dedupeValues(
      normalizeQueryValues(rawTagValues).map((value) => normalizeTagValue(tagName, value)),
    );
    if (tagValues.length > 0) {
      tags.set(tagName, tagValues);
    }
  }

  return { ids, authors, kinds, tags };
}

function matchesNostrEventQuery(event: StoredNostrEvent, query: NormalizedNostrEventQuery): boolean {
  if (query.ids.length > 0 && !query.ids.includes(event.id)) {
    return false;
  }
  if (query.authors.length > 0 && !query.authors.includes(event.pubkey)) {
    return false;
  }
  if (query.kinds.length > 0 && !query.kinds.includes(event.kind)) {
    return false;
  }

  for (const [tagName, tagValues] of query.tags) {
    const matchesTag = event.tags.some(([candidateTagName, candidateTagValue]) => {
      if (typeof candidateTagName !== 'string' || typeof candidateTagValue !== 'string') {
        return false;
      }

      const normalizedCandidateName = candidateTagName.toLowerCase();
      if (normalizedCandidateName !== tagName) {
        return false;
      }

      return tagValues.includes(normalizeTagValue(tagName, candidateTagValue));
    });

    if (!matchesTag) {
      return false;
    }
  }

  return true;
}

function selectNostrEventQueryPlan(
  query: NormalizedNostrEventQuery,
  manifest: NostrEventManifest | null,
  bounded: boolean,
  hasUntil: boolean,
): NostrEventQueryPlan {
  if (query.ids.length > 0) {
    return { type: 'ids', prefixes: [] };
  }

  const dTagValues = query.tags.size === 1 ? query.tags.get('d') : undefined;
  if (
    dTagValues
    && dTagValues.length > 0
    && !hasUntil
    && query.authors.length > 0
    && query.kinds.length > 0
    && manifest?.parameterizedReplaceable
    && query.kinds.every(isParameterizedReplaceableKind)
  ) {
    return {
      type: 'replaceable',
      indexName: MANIFEST_PARAMETERIZED_REPLACEABLE,
      prefixes: [],
      keys: query.authors.flatMap((author) =>
        query.kinds.flatMap((kind) =>
          dTagValues.map((dTag) => parameterizedReplaceableKey(author, kind, dTag)),
        ),
      ),
    };
  }

  if (query.tags.size === 1 && manifest?.byTag) {
    const firstTag = query.tags.entries().next().value;
    if (firstTag) {
      const [tagName, tagValues] = firstTag;
      return {
        type: 'index',
        indexName: MANIFEST_BY_TAG,
        prefixes: tagValues.map((tagValue) => tagPrefix(tagName, tagValue)),
      };
    }
  }

  if (
    query.tags.size === 0
    && !hasUntil
    && query.authors.length > 0
    && query.kinds.length > 0
    && manifest?.replaceable
    && query.kinds.every(isReplaceableKind)
  ) {
    return {
      type: 'replaceable',
      indexName: MANIFEST_REPLACEABLE,
      prefixes: [],
      keys: query.authors.flatMap((author) => query.kinds.map((kind) => replaceableKey(author, kind))),
    };
  }

  // A bounded page across many authors should stop at the global page limit.
  // The author-bearing index can reject unrelated events before reading blobs.
  if (
    bounded
    && manifest?.byKindTimeAuthor
    && query.authors.length >= 12
    && query.kinds.length > 0
    && !query.kinds.every(isReplaceableKind)
  ) {
    return {
      type: 'index',
      indexName: MANIFEST_BY_KIND_TIME_AUTHOR,
      prefixes: query.kinds.map((kind) => `${padKind(kind)}:`),
    };
  }

  if (query.authors.length > 0) {
    if (
      query.kinds.length > 0
      && manifest?.byAuthorKindTime
      && (query.kinds.length === 1 || query.authors.length * query.kinds.length <= MAX_AUTHOR_KIND_PREFIXES)
    ) {
      return {
        type: 'index',
        indexName: MANIFEST_BY_AUTHOR_KIND_TIME,
        prefixes: query.authors.flatMap((author) => query.kinds.map((kind) => `${author}:${padKind(kind)}:`)),
      };
    }

    return {
      type: 'index',
      indexName: MANIFEST_BY_AUTHOR_TIME,
      prefixes: query.authors.map((author) => `${author}:`),
    };
  }

  if (query.kinds.length > 0) {
    return {
      type: 'index',
      indexName: MANIFEST_BY_KIND_TIME,
      prefixes: query.kinds.map((kind) => `${padKind(kind)}:`),
    };
  }

  return {
    type: 'index',
    indexName: MANIFEST_BY_TIME,
    prefixes: [''],
  };
}

function manifestIndexRoot(manifest: NostrEventManifest, indexName: string): CID | null {
  switch (indexName) {
    case MANIFEST_BY_ID: return manifest.byId;
    case MANIFEST_BY_AUTHOR_TIME: return manifest.byAuthorTime;
    case MANIFEST_BY_AUTHOR_KIND_TIME: return manifest.byAuthorKindTime;
    case MANIFEST_BY_KIND_TIME: return manifest.byKindTime;
    case MANIFEST_BY_KIND_TIME_AUTHOR: return manifest.byKindTimeAuthor;
    case MANIFEST_BY_TIME: return manifest.byTime;
    case MANIFEST_BY_TAG: return manifest.byTag;
    case MANIFEST_REPLACEABLE: return manifest.replaceable;
    case MANIFEST_PARAMETERIZED_REPLACEABLE: return manifest.parameterizedReplaceable;
    default: return null;
  }
}

function mergeQueriedEvents(eventGroups: StoredNostrEvent[][], limit?: number): StoredNostrEvent[] {
  const merged = new Map<string, StoredNostrEvent>();

  for (const group of eventGroups) {
    for (const event of group) {
      const current = merged.get(event.id);
      if (!current || compareEvents(event, current) > 0) {
        merged.set(event.id, event);
      }
    }
  }

  const ordered = [...merged.values()].sort((left, right) => compareEvents(right, left));
  return limit === undefined ? ordered : ordered.slice(0, limit);
}

const UTF8_ENCODER = new TextEncoder();

function canonicalEventIdPayload(event: Omit<StoredNostrEvent, 'id' | 'sig'>): string {
  return JSON.stringify([0, event.pubkey, event.created_at, event.kind, event.tags, event.content]);
}

async function computeCanonicalEventId(event: Omit<StoredNostrEvent, 'sig'>): Promise<string> {
  const payload = canonicalEventIdPayload(event);
  return toHex(await sha256(UTF8_ENCODER.encode(payload)));
}

const DEFAULT_MANIFEST_CACHE_SIZE = 16;

function manifestCidKey(cid: CID): string {
  return `${toHex(cid.hash)}:${cid.key ? toHex(cid.key) : ''}`;
}

export interface NostrEventStoreOptions {
  /** Optional shared LRU manifest cache reused across store/reader instances. */
  manifestCache?: Map<string, NostrEventManifest>;
}

export class NostrEventStore {
  private readonly store: Store;
  private readonly tree: HashTree;
  private readonly btree: BTree;
  private readonly manifestCache: Map<string, NostrEventManifest>;
  private readonly inFlightManifests = new Map<string, Promise<NostrEventManifest>>();

  constructor(store: Store, options?: NostrEventStoreOptions) {
    this.store = store;
    this.tree = new HashTree({ store });
    this.btree = new BTree(store);
    this.manifestCache = options?.manifestCache ?? new Map<string, NostrEventManifest>();
  }

  encodeEvent(event: StoredNostrEvent): Uint8Array {
    return encodeStoredNostrEventMsgpack(this.validateEventShape(event));
  }

  decodeEvent(data: Uint8Array): StoredNostrEvent {
    return decodeStoredNostrEventMsgpack(data);
  }

  async add(root: CID | null, event: StoredNostrEvent): Promise<CID> {
    const normalized = await this.validateEvent(event);
    const manifest = await this.getManifest(root);
    // The validated event id commits to immutable event contents. Replayed
    // relay history and outbox retries must not replace derived collection keys.
    if (root && await this.btree.getLink(manifest.byId, normalized.id)) {
      return root;
    }
    const decision = await this.resolveReplaceableDecision(manifest, normalized);
    if (!decision.accept) {
      if (!root) {
        throw new Error('Rejecting replaceable event without an existing manifest root');
      }
      return root;
    }

    const eventBytes = this.encodeEvent(normalized);
    const { cid: eventCid } = await this.tree.putFile(eventBytes);
    const writer = this.collectionWriterFromManifest(manifest);
    if (decision.replaced?.event) {
      await writer.replace(normalized, eventCid, decision.replaced.event);
    } else {
      await writer.put(normalized, eventCid);
    }

    const nextManifest = collectionManifestToNostrEventManifest(writer.manifest());
    const manifestRoot = await this.writeManifest(nextManifest);
    if (!manifestRoot) {
      throw new Error('Failed to create Nostr event manifest');
    }

    // Replaced event bytes can still be referenced by another index or snapshot.
    // Reclaim unreferenced blocks at the store's root-aware eviction boundary.

    return manifestRoot;
  }

  async build(root: CID | null, events: StoredNostrEvent[]): Promise<CID | null> {
    const normalized = retainLatestReplaceableEvents(
      await Promise.all(events.map((event) => this.validateEvent(event))),
    );
    normalized.sort(compareEvents);

    if (normalized.length === 0) {
      return root;
    }

    if (root) {
      let current = root;
      for (const event of normalized) {
        current = await this.add(current, event);
      }
      return current;
    }

    const writer = this.collectionWriterFromManifest(this.emptyManifest());
    await writer.rebuild(await Promise.all(normalized.map(async (event) => {
      const { cid } = await this.tree.putFile(this.encodeEvent(event));
      return { item: event, cid };
    })));

    return await this.writeManifest(collectionManifestToNostrEventManifest(writer.manifest()));
  }

  async getById(root: CID | null, eventId: string): Promise<StoredNostrEvent | null> {
    const manifest = await this.getManifest(root);
    const eventCid = await this.btree.getLink(manifest.byId, validateHex64(eventId, 'event id'));
    if (!eventCid) {
      return null;
    }

    return this.readStoredEvent(eventCid);
  }

  /**
   * Check which event IDs exist in `by-id` without reading or decoding event blobs.
   */
  async existingIds(
    root: CID | null,
    eventIds: readonly string[],
    options: { concurrency?: number; signal?: AbortSignal } = {},
  ): Promise<Set<string>> {
    const present = new Set<string>();
    if (!root || eventIds.length === 0) {
      return present;
    }
    const uniqueIds = dedupeValues(eventIds.map((id) => validateHex64(id, 'event id')));
    const manifest = await this.getManifest(root);
    if (!manifest.byId) {
      return present;
    }
    await this.btree.getLinks(manifest.byId, uniqueIds, {
      concurrency: options.concurrency ?? DEFAULT_POINT_LOOKUP_CONCURRENCY,
      signal: options.signal,
      onMatch: (key) => {
        present.add(key);
      },
    });
    return present;
  }

  /** Remove an event from every index without deleting blocks used by older roots. */
  async delete(root: CID | null, eventId: string): Promise<CID | null> {
    if (!root) return null;
    const manifest = await this.getManifest(root);
    const eventCid = await this.btree.getLink(manifest.byId, validateHex64(eventId, 'event id'));
    if (!eventCid) return root;
    const event = await this.readStoredEvent(eventCid);
    const writer = this.collectionWriterFromManifest(manifest);
    await writer.delete(event);
    return this.writeManifest(collectionManifestToNostrEventManifest(writer.manifest()));
  }

  /**
   * Remove multiple events from every index in a single writer/manifest commit
   * instead of rewriting the manifest and metadata once per ID.
   */
  async deleteMany(root: CID | null, eventIds: readonly string[]): Promise<CID | null> {
    if (!root || eventIds.length === 0) {
      return root;
    }
    const uniqueIds = dedupeValues(eventIds.map((id) => validateHex64(id, 'event id')));
    if (uniqueIds.length === 1) {
      return this.delete(root, uniqueIds[0]!);
    }
    const manifest = await this.getManifest(root);
    if (!manifest.byId) {
      return root;
    }
    const existing = await this.queryByIds(manifest.byId, {
      ids: uniqueIds,
      authors: [],
      kinds: [],
      tags: new Map(),
    });
    if (existing.length === 0) {
      return root;
    }
    const writer = this.collectionWriterFromManifest(manifest);
    for (const event of existing) {
      await writer.delete(event);
    }
    return this.writeManifest(collectionManifestToNostrEventManifest(writer.manifest()));
  }

  async listByAuthor(root: CID | null, pubkey: string, options: ListEventsOptions = {}): Promise<StoredNostrEvent[]> {
    return this.collectEvents(
      await this.getManifest(root),
      MANIFEST_BY_AUTHOR_TIME,
      `${validateHex64(pubkey, 'pubkey')}:`,
      options,
    );
  }

  async listByAuthorAndKind(
    root: CID | null,
    pubkey: string,
    kind: number,
    options: ListEventsOptions = {}
  ): Promise<StoredNostrEvent[]> {
    return this.collectEvents(
      await this.getManifest(root),
      MANIFEST_BY_AUTHOR_KIND_TIME,
      `${validateHex64(pubkey, 'pubkey')}:${validateKind(kind).toString(16).padStart(8, '0')}:`,
      options,
    );
  }

  async *streamByAuthor(
    root: CID | null,
    pubkey: string,
    options: ListEventsOptions = {},
  ): AsyncGenerator<StoredNostrEvent> {
    yield* this.streamEvents(
      await this.getManifest(root),
      MANIFEST_BY_AUTHOR_TIME,
      `${validateHex64(pubkey, 'pubkey')}:`,
      options,
    );
  }

  async *streamByAuthorAndKind(
    root: CID | null,
    pubkey: string,
    kind: number,
    options: ListEventsOptions = {},
  ): AsyncGenerator<StoredNostrEvent> {
    yield* this.streamEvents(
      await this.getManifest(root),
      MANIFEST_BY_AUTHOR_KIND_TIME,
      `${validateHex64(pubkey, 'pubkey')}:${validateKind(kind).toString(16).padStart(8, '0')}:`,
      options,
    );
  }

  async query(
    root: CID | null,
    query: NostrEventQuery = {},
    options: ListEventsOptions = {},
  ): Promise<StoredNostrEvent[]> {
    options.signal?.throwIfAborted();
    if (options.limit === 0) {
      return [];
    }
    if (options.since !== undefined && options.until !== undefined && options.since > options.until) {
      return [];
    }
    const normalizedQuery = normalizeNostrEventQuery(query);
    const manifest = await this.getManifest(root);
    options.signal?.throwIfAborted();
    const plan = selectNostrEventQueryPlan(
      normalizedQuery,
      manifest,
      options.limit !== undefined,
      options.until !== undefined,
    );

    if (plan.type === 'ids') {
      return this.queryByIds(manifest.byId, normalizedQuery, options);
    }

    if (plan.type === 'replaceable') {
      return this.queryPointKeys(
        manifestIndexRoot(manifest, plan.indexName!),
        plan.keys ?? [],
        normalizedQuery,
        options,
      );
    }

    const indexRoot = manifestIndexRoot(manifest, plan.indexName!);
    if (!indexRoot) {
      return [];
    }
    const events = await queryTimeOrderedRangePlan({
      btree: this.btree,
      indexRoot,
      prefixes: plan.prefixes,
      isKindTimeAuthor: plan.indexName === MANIFEST_BY_KIND_TIME_AUTHOR,
      authors: normalizedQuery.authors,
      since: options.since,
      until: options.until,
      limit: options.limit,
      concurrency: options.concurrency,
      maxParallel: options.maxParallel,
      signal: options.signal,
      readEvent: (cid) => this.tryReadStoredEvent(cid, options.strict),
      matchesQuery: (event) => matchesNostrEventQuery(event, normalizedQuery),
    });

    return mergeQueriedEvents([events], options.limit);
  }

  async *streamQuery(
    root: CID | null,
    query: NostrEventQuery = {},
    options: ListEventsOptions = {},
  ): AsyncGenerator<StoredNostrEvent> {
    options.signal?.throwIfAborted();
    const normalizedQuery = normalizeNostrEventQuery(query);
    const manifest = normalizedQuery.ids.length ? null : await this.getManifest(root);
    const plan = selectNostrEventQueryPlan(
      normalizedQuery,
      manifest,
      options.limit !== undefined,
      options.until !== undefined,
    );

    if (plan.type !== 'index' || plan.prefixes.length !== 1) {
      for (const event of await this.query(root, query, options)) {
        yield event;
      }
      return;
    }

    yield* this.streamEvents(
      manifest!,
      plan.indexName!,
      plan.prefixes[0] ?? '',
      options,
      normalizedQuery,
    );
  }

  async getReplaceable(root: CID | null, pubkey: string, kind: number): Promise<StoredNostrEvent | null> {
    const manifest = await this.getManifest(root);
    const eventCid = await this.btree.getLink(
      manifest.replaceable,
      replaceableKey(validateHex64(pubkey, 'pubkey'), validateKind(kind)),
    );

    return eventCid ? this.readStoredEvent(eventCid) : null;
  }

  async listRecent(root: CID | null, options: ListEventsOptions = {}): Promise<StoredNostrEvent[]> {
    return this.collectEvents(
      await this.getManifest(root),
      MANIFEST_BY_TIME,
      '',
      options,
    );
  }

  async *streamRecent(
    root: CID | null,
    options: ListEventsOptions = {},
  ): AsyncGenerator<StoredNostrEvent> {
    yield* this.streamEvents(
      await this.getManifest(root),
      MANIFEST_BY_TIME,
      '',
      options,
    );
  }

  async listByTag(
    root: CID | null,
    tagName: string,
    tagValue: string,
    options: ListEventsOptions = {}
  ): Promise<StoredNostrEvent[]> {
    return this.collectEvents(
      await this.getManifest(root),
      MANIFEST_BY_TAG,
      tagPrefix(tagName, tagValue),
      options,
    );
  }

  async *streamByTag(
    root: CID | null,
    tagName: string,
    tagValue: string,
    options: ListEventsOptions = {},
  ): AsyncGenerator<StoredNostrEvent> {
    yield* this.streamEvents(
      await this.getManifest(root),
      MANIFEST_BY_TAG,
      tagPrefix(tagName, tagValue),
      options,
    );
  }

  async getParameterizedReplaceable(
    root: CID | null,
    pubkey: string,
    kind: number,
    dTag: string
  ): Promise<StoredNostrEvent | null> {
    const manifest = await this.getManifest(root);
    const eventCid = await this.btree.getLink(
      manifest.parameterizedReplaceable,
      parameterizedReplaceableKey(
        validateHex64(pubkey, 'pubkey'),
        validateKind(kind),
        dTag,
      ),
    );

    return eventCid ? this.readStoredEvent(eventCid) : null;
  }

  async getManifest(root: CID | null): Promise<NostrEventManifest> {
    if (!root) {
      return this.emptyManifest();
    }

    const cacheKey = manifestCidKey(root);
    const cached = this.manifestCache.get(cacheKey);
    if (cached) {
      this.manifestCache.delete(cacheKey);
      this.manifestCache.set(cacheKey, cached);
      return cached;
    }

    let pending = this.inFlightManifests.get(cacheKey);
    if (!pending) {
      pending = this.tree.listDirectory(root).then((entries) => {
        const getCid = (name: string): CID | null => entries.find(entry => entry.name === name)?.cid ?? null;
        const manifest: NostrEventManifest = {
          byId: getCid(MANIFEST_BY_ID),
          byAuthorTime: getCid(MANIFEST_BY_AUTHOR_TIME),
          byAuthorKindTime: getCid(MANIFEST_BY_AUTHOR_KIND_TIME),
          byKindTime: getCid(MANIFEST_BY_KIND_TIME),
          byKindTimeAuthor: getCid(MANIFEST_BY_KIND_TIME_AUTHOR),
          byTime: getCid(MANIFEST_BY_TIME),
          byTag: getCid(MANIFEST_BY_TAG),
          replaceable: getCid(MANIFEST_REPLACEABLE),
          parameterizedReplaceable: getCid(MANIFEST_PARAMETERIZED_REPLACEABLE),
        };
        if (this.manifestCache.size >= DEFAULT_MANIFEST_CACHE_SIZE) {
          const oldest = this.manifestCache.keys().next().value;
          if (oldest !== undefined) {
            this.manifestCache.delete(oldest);
          }
        }
        this.manifestCache.set(cacheKey, manifest);
        return manifest;
      }).finally(() => {
        this.inFlightManifests.delete(cacheKey);
      });
      this.inFlightManifests.set(cacheKey, pending);
    }

    return pending;
  }

  async getCollectionManifest(
    root: CID | null,
    sourceId: string = DEFAULT_NOSTR_EVENT_COLLECTION_SOURCE_ID,
  ): Promise<CollectionManifest> {
    return nostrEventManifestToCollectionManifest(await this.getManifest(root), sourceId);
  }

  async getCollectionSource(
    root: CID | null,
    sourceId: string = DEFAULT_NOSTR_EVENT_COLLECTION_SOURCE_ID,
  ): Promise<CollectionSource> {
    return new CollectionSource(this.store, await this.getCollectionManifest(root, sourceId));
  }

  async listByKind(
    root: CID | null,
    kind: number,
    options: ListEventsOptions = {}
  ): Promise<StoredNostrEvent[]> {
    return this.collectEvents(
      await this.getManifest(root),
      MANIFEST_BY_KIND_TIME,
      `${validateKind(kind).toString(16).padStart(8, '0')}:`,
      options,
    );
  }

  async *streamByKind(
    root: CID | null,
    kind: number,
    options: ListEventsOptions = {},
  ): AsyncGenerator<StoredNostrEvent> {
    yield* this.streamEvents(
      await this.getManifest(root),
      MANIFEST_BY_KIND_TIME,
      `${validateKind(kind).toString(16).padStart(8, '0')}:`,
      options,
    );
  }

  private async collectEvents(
    manifest: NostrEventManifest,
    indexName: string,
    prefix: string,
    options: ListEventsOptions = {},
    query: NormalizedNostrEventQuery = EMPTY_NOSTR_EVENT_QUERY,
  ): Promise<StoredNostrEvent[]> {
    const events: StoredNostrEvent[] = [];
    for await (const event of this.streamEvents(manifest, indexName, prefix, options, query)) {
      events.push(event);
    }
    return events;
  }

  private async *streamEvents(
    manifest: NostrEventManifest,
    indexName: string,
    prefix: string,
    options: ListEventsOptions = {},
    query: NormalizedNostrEventQuery = EMPTY_NOSTR_EVENT_QUERY,
  ): AsyncGenerator<StoredNostrEvent> {
    options.signal?.throwIfAborted();
    if (options.limit === 0) {
      return;
    }
    const manifestRoot = manifestIndexRoot(manifest, indexName);
    if (!manifestRoot) {
      return;
    }
    const bounds = indexName === MANIFEST_BY_ID
      ? null
      : buildTimeRangeBounds(prefix, options.since, options.until);
    const maxParallel = options.maxParallel ?? (indexName === MANIFEST_BY_KIND_TIME_AUTHOR ? 16 : 6);
    const concurrency = Math.max(1, Math.trunc(options.concurrency ?? DEFAULT_POINT_LOOKUP_CONCURRENCY));
    const authorFilter = query.authors.length > 0 ? new Set(query.authors) : null;
    const iterator = indexName === MANIFEST_BY_ID
      ? this.btree.prefixLinks(manifestRoot, prefix, { maxParallel, signal: options.signal })[Symbol.asyncIterator]()
      : this.btree.rangeLinks(manifestRoot, bounds?.start, bounds?.end, {
          maxParallel,
          signal: options.signal,
        })[Symbol.asyncIterator]();

    let emitted = 0;
    let sourceDone = false;
    const inFlight: Array<Promise<StoredNostrEvent | null>> = [];

    const fillWindow = async (): Promise<void> => {
      const remaining = options.limit !== undefined ? options.limit - emitted : concurrency;
      const targetWindow = Math.max(1, Math.min(concurrency, remaining));
      while (!sourceDone && inFlight.length < targetWindow) {
        options.signal?.throwIfAborted();
        const next = await iterator.next();
        if (next.done) {
          sourceDone = true;
          break;
        }
        const [key, eventCid] = next.value;
        if (indexName !== MANIFEST_BY_ID) {
          const parts = indexName === MANIFEST_BY_KIND_TIME_AUTHOR ? key.split(':') : null;
          const createdAt = createdAtFromIndexKey(parts ? `${parts[1]}:${parts[3]}` : key);
          if (options.until !== undefined && createdAt > options.until) {
            continue;
          }
          if (options.since !== undefined && createdAt < options.since) {
            sourceDone = true;
            break;
          }
          if (parts && authorFilter && !authorFilter.has(parts[2]!)) {
            continue;
          }
        }
        inFlight.push(this.tryReadStoredEvent(eventCid, options.strict));
      }
    };

    try {
      while (true) {
        await fillWindow();
        if (inFlight.length === 0) {
          break;
        }
        const event = await inFlight.shift()!;
        options.signal?.throwIfAborted();
        if (!event) {
          continue;
        }
        if (!matchesNostrEventQuery(event, query)) {
          continue;
        }
        yield event;
        emitted += 1;
        if (options.limit !== undefined && emitted >= options.limit) {
          break;
        }
      }
    } finally {
      for (const pending of inFlight) {
        void pending.catch(() => undefined);
      }
      await iterator.return?.(undefined);
    }
  }

  private async queryByIds(
    byIdRoot: CID | null,
    query: NormalizedNostrEventQuery,
    options: ListEventsOptions = {},
  ): Promise<StoredNostrEvent[]> {
    return this.queryPointKeys(byIdRoot, query.ids, query, options);
  }

  private async queryPointKeys(
    indexRoot: CID | null,
    keys: readonly string[],
    query: NormalizedNostrEventQuery,
    options: ListEventsOptions = {},
  ): Promise<StoredNostrEvent[]> {
    if (!indexRoot || keys.length === 0) {
      return [];
    }
    const concurrency = Math.max(1, Math.trunc(options.concurrency ?? DEFAULT_POINT_LOOKUP_CONCURRENCY));
    const pendingReads: Array<Promise<StoredNostrEvent | null>> = [];
    let activeReads = 0;
    const readWaiters: Array<() => void> = [];
    const acquireRead = async (): Promise<void> => {
      if (activeReads < concurrency) {
        activeReads += 1;
        return;
      }
      await new Promise<void>((resolve) => readWaiters.push(resolve));
      activeReads += 1;
    };
    const releaseRead = (): void => {
      activeReads -= 1;
      readWaiters.shift()?.();
    };

    let decoded: Array<StoredNostrEvent | null>;
    try {
      await this.btree.getLinks(indexRoot, keys, {
        concurrency,
        signal: options.signal,
        onMatch: (_key, cid) => {
          pendingReads.push((async () => {
            await acquireRead();
            try {
              options.signal?.throwIfAborted();
              return await this.tryReadStoredEvent(cid, options.strict);
            } finally {
              releaseRead();
            }
          })());
        },
      });
      decoded = await Promise.all(pendingReads);
    } catch (error) {
      for (const pending of pendingReads) {
        void pending.catch(() => undefined);
      }
      throw error;
    }
    const events: StoredNostrEvent[] = [];
    for (const event of decoded) {
      if (!event) continue;
      if (options.until !== undefined && event.created_at > options.until) continue;
      if (options.since !== undefined && event.created_at < options.since) continue;
      if (!matchesNostrEventQuery(event, query)) continue;
      events.push(event);
    }

    events.sort((left, right) => compareEvents(right, left));
    return options.limit === undefined ? events : events.slice(0, options.limit);
  }

  private async readStoredEvent(eventCid: CID): Promise<StoredNostrEvent> {
    const data = await this.tree.readFile(eventCid);
    if (!data) {
      throw new Error('Stored Nostr event blob is missing');
    }

    return this.decodeEvent(data);
  }

  private async tryReadStoredEvent(eventCid: CID, strict = false): Promise<StoredNostrEvent | null> {
    try {
      return await this.readStoredEvent(eventCid);
    } catch (error) {
      if (strict) {
        throw error;
      }
      if (error instanceof Error && error.message === 'Stored Nostr event blob is missing') {
        return null;
      }
      console.warn('Skipping unreadable stored Nostr event', error);
      return null;
    }
  }

  private emptyManifest(): NostrEventManifest {
    return {
      byId: null,
      byAuthorTime: null,
      byAuthorKindTime: null,
      byKindTime: null,
      byKindTimeAuthor: null,
      byTime: null,
      byTag: null,
      replaceable: null,
      parameterizedReplaceable: null,
    };
  }

  private collectionWriterFromManifest(manifest: NostrEventManifest) {
    return createNostrEventCollectionWriter(this.store, manifest);
  }

  private async resolveReplaceableDecision(
    manifest: NostrEventManifest,
    event: StoredNostrEvent,
  ): Promise<{ accept: boolean; replaced?: { event: StoredNostrEvent; cid: CID } }> {
    const slot = isReplaceableKind(event.kind)
      ? {
        indexName: MANIFEST_REPLACEABLE,
        key: replaceableKey(event.pubkey, event.kind),
      }
      : isParameterizedReplaceableKind(event.kind)
        ? {
          indexName: MANIFEST_PARAMETERIZED_REPLACEABLE,
          key: parameterizedReplaceableKey(event.pubkey, event.kind, getDTag(event) ?? ''),
        }
        : null;

    if (!slot) {
      return { accept: true };
    }

    const existingCid = await this.btree.getLink(manifestIndexRoot(manifest, slot.indexName), slot.key);
    if (!existingCid) {
      return { accept: true };
    }

    try {
      const existingEvent = await this.readStoredEvent(existingCid);
      if (compareReplaceableEvents(event, existingEvent) > 0) {
        return {
          accept: true,
          replaced: {
            event: existingEvent,
            cid: existingCid,
          },
        };
      }
      return { accept: false };
    } catch (error) {
      if (error instanceof Error && error.message === 'Stored Nostr event blob is missing') {
        return { accept: true };
      }
      throw error;
    }
  }

  private async writeManifest(manifest: NostrEventManifest): Promise<CID | null> {
    const entries = [];
    const rootMetadata = nostrEventCollectionManifestMetadata(manifest);

    if (manifest.byId) {
      entries.push({ name: MANIFEST_BY_ID, cid: manifest.byId, size: 0, type: LinkType.Dir });
    }
    if (manifest.byAuthorTime) {
      entries.push({ name: MANIFEST_BY_AUTHOR_TIME, cid: manifest.byAuthorTime, size: 0, type: LinkType.Dir });
    }
    if (manifest.byAuthorKindTime) {
      entries.push({ name: MANIFEST_BY_AUTHOR_KIND_TIME, cid: manifest.byAuthorKindTime, size: 0, type: LinkType.Dir });
    }
    if (manifest.byKindTime) {
      entries.push({ name: MANIFEST_BY_KIND_TIME, cid: manifest.byKindTime, size: 0, type: LinkType.Dir });
    }
    if (manifest.byKindTimeAuthor) {
      entries.push({ name: MANIFEST_BY_KIND_TIME_AUTHOR, cid: manifest.byKindTimeAuthor, size: 0, type: LinkType.Dir });
    }
    if (manifest.byTime) {
      entries.push({ name: MANIFEST_BY_TIME, cid: manifest.byTime, size: 0, type: LinkType.Dir });
    }
    if (manifest.byTag) {
      entries.push({ name: MANIFEST_BY_TAG, cid: manifest.byTag, size: 0, type: LinkType.Dir });
    }
    if (manifest.replaceable) {
      entries.push({ name: MANIFEST_REPLACEABLE, cid: manifest.replaceable, size: 0, type: LinkType.Dir });
    }
    if (manifest.parameterizedReplaceable) {
      entries.push({
        name: MANIFEST_PARAMETERIZED_REPLACEABLE,
        cid: manifest.parameterizedReplaceable,
        size: 0,
        type: LinkType.Dir,
      });
    }
    if (rootMetadata) {
      const metadataBytes = serializeCollectionManifestMetadata(rootMetadata);
      const { cid, size } = await this.tree.putFile(metadataBytes);
      entries.push({
        name: COLLECTION_MANIFEST_METADATA_FILE,
        cid,
        size,
        type: LinkType.File,
      });
    }

    if (entries.length === 0) {
      return null;
    }

    const { cid } = await this.tree.putDirectory(entries);
    this.cacheManifest(cid, manifest);
    return cid;
  }

  private cacheManifest(root: CID, manifest: NostrEventManifest): void {
    const cacheKey = manifestCidKey(root);
    this.manifestCache.delete(cacheKey);
    if (this.manifestCache.size >= DEFAULT_MANIFEST_CACHE_SIZE) {
      const oldest = this.manifestCache.keys().next().value;
      if (oldest !== undefined) {
        this.manifestCache.delete(oldest);
      }
    }
    this.manifestCache.set(cacheKey, manifest);
  }

  private validateEventShape(event: StoredNostrEvent): StoredNostrEvent {
    return validateEventShape(event);
  }

  private async validateEvent(event: StoredNostrEvent): Promise<StoredNostrEvent> {
    const normalized = this.validateEventShape(event);
    const computedId = await computeCanonicalEventId(normalized);
    if (computedId !== normalized.id) {
      throw new Error(`Event id mismatch: expected ${computedId}, got ${normalized.id}`);
    }

    return normalized;
  }
}
