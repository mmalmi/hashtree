import { decode, encode } from '@msgpack/msgpack';
import {
  CollectionSource,
  serializeCollectionManifestMetadata,
  type CollectionManifest,
} from '@hashtree/collection';
import { HashTree, LinkType, type CID, type Store, toHex, sha256 } from '@hashtree/core';
import { BTree } from '@hashtree/index';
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
  mapConcurrent,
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
import { assertStringArray, validateEventShape, validateHex64, validateKind } from './eventValidation.js';

export const NOSTR_EVENT_ENVELOPE_VERSION = 1;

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

function canonicalEventIdPayload(event: Omit<StoredNostrEvent, 'id' | 'sig'>): string {
  return JSON.stringify([0, event.pubkey, event.created_at, event.kind, event.tags, event.content]);
}

async function computeCanonicalEventId(event: Omit<StoredNostrEvent, 'sig'>): Promise<string> {
  const payload = canonicalEventIdPayload(event);
  return toHex(await sha256(new TextEncoder().encode(payload)));
}

export function encodeStoredNostrEventMsgpack(event: StoredNostrEvent): Uint8Array {
  const normalized = validateEventShape(event);
  return encode([
    NOSTR_EVENT_ENVELOPE_VERSION,
    normalized.id,
    normalized.pubkey,
    normalized.created_at,
    normalized.kind,
    normalized.tags,
    normalized.content,
    normalized.sig,
  ]);
}

const eventTextDecoder = new TextDecoder('utf-8', { ignoreBOM: true, fatal: true });

function decodeEventText(value: unknown): string {
  if (!(value instanceof Uint8Array)) {
    throw new Error('Invalid Nostr event envelope string');
  }
  return eventTextDecoder.decode(value);
}

const NOSTR_EVENT_MSGPACK_DECODE_OPTIONS = {
  maxArrayLength: 100_000,
  maxMapLength: 100_000,
  maxStrLength: 16 * 1024 * 1024,
  maxBinLength: 16 * 1024 * 1024,
  maxExtLength: 0,
} as const;

export function decodeStoredNostrEventMsgpack(data: Uint8Array): StoredNostrEvent {
  const bytes = new Uint8Array(data);
  const decoded = decode(bytes, NOSTR_EVENT_MSGPACK_DECODE_OPTIONS);
  if (!Array.isArray(decoded) || decoded.length !== 8) {
    throw new Error('Invalid Nostr event envelope');
  }

  const [
    version,
    id,
    pubkey,
    createdAt,
    kind,
    tags,
    content,
    sig,
  ] = decoded;

  if (version !== NOSTR_EVENT_ENVELOPE_VERSION) {
    throw new Error(`Unsupported Nostr event envelope version: ${String(version)}`);
  }
  if (typeof id !== 'string' || typeof pubkey !== 'string' || typeof content !== 'string' || typeof sig !== 'string') {
    throw new Error('Invalid Nostr event envelope fields');
  }
  if (typeof createdAt !== 'number' || !Number.isInteger(createdAt) || createdAt < 0) {
    throw new Error('Invalid Nostr event created_at');
  }
  if (typeof kind !== 'number' || !Number.isInteger(kind) || kind < 0) {
    throw new Error('Invalid Nostr event kind');
  }

  assertStringArray(tags);

  // MessagePack's default UTF-8 fast path strips leading U+FEFF. Decode the
  // original string bytes only after checking their types: rawStrings alone
  // cannot distinguish a MessagePack string from a binary value.
  const raw = decode(bytes, { ...NOSTR_EVENT_MSGPACK_DECODE_OPTIONS, rawStrings: true }) as unknown[];
  const rawTags = raw[5] as unknown[][];

  return validateEventShape({
    id: decodeEventText(raw[1]),
    pubkey: decodeEventText(raw[2]),
    created_at: createdAt,
    kind,
    tags: rawTags.map(tag => tag.map(decodeEventText)),
    content: decodeEventText(raw[6]),
    sig: decodeEventText(raw[7]),
  });
}

export class NostrEventStore {
  private readonly store: Store;
  private readonly tree: HashTree;

  constructor(store: Store) {
    this.store = store;
    this.tree = new HashTree({ store });
  }

  encodeEvent(event: StoredNostrEvent): Uint8Array {
    return encodeStoredNostrEventMsgpack(this.validateEventShape(event));
  }

  decodeEvent(data: Uint8Array): StoredNostrEvent {
    return this.validateEventShape(decodeStoredNostrEventMsgpack(data));
  }

  async add(root: CID | null, event: StoredNostrEvent): Promise<CID> {
    const normalized = await this.validateEvent(event);
    const manifest = await this.getManifest(root);
    // The validated event id commits to immutable event contents. Replayed
    // relay history and outbox retries must not replace derived collection keys.
    if (root && await this.collectionSourceFromManifest(manifest).get(normalized.id)) {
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
    const source = this.collectionSourceFromManifest(await this.getManifest(root));
    const eventCid = await source.get(validateHex64(eventId, 'event id'));
    if (!eventCid) {
      return null;
    }

    return this.readStoredEvent(eventCid);
  }

  /** Remove an event from every index without deleting blocks used by older roots. */
  async delete(root: CID | null, eventId: string): Promise<CID | null> {
    const event = await this.getById(root, eventId);
    if (!event) return root;
    const writer = this.collectionWriterFromManifest(await this.getManifest(root));
    await writer.delete(event);
    return this.writeManifest(collectionManifestToNostrEventManifest(writer.manifest()));
  }

  async listByAuthor(root: CID | null, pubkey: string, options: ListEventsOptions = {}): Promise<StoredNostrEvent[]> {
    return this.collectEvents(
      this.collectionSourceFromManifest(await this.getManifest(root)),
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
      this.collectionSourceFromManifest(await this.getManifest(root)),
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
      this.collectionSourceFromManifest(await this.getManifest(root)),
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
      this.collectionSourceFromManifest(await this.getManifest(root)),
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
      return this.queryPointKeys(manifest.replaceable, plan.keys ?? [], normalizedQuery, options);
    }

    const indexRoot = manifestIndexRoot(manifest, plan.indexName!);
    if (!indexRoot) {
      return [];
    }
    const events = await queryTimeOrderedRangePlan({
      btree: new BTree(this.store),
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
      this.collectionSourceFromManifest(manifest!),
      plan.indexName!,
      plan.prefixes[0] ?? '',
      options,
      normalizedQuery,
    );
  }

  async getReplaceable(root: CID | null, pubkey: string, kind: number): Promise<StoredNostrEvent | null> {
    const source = this.collectionSourceFromManifest(await this.getManifest(root));
    const eventCid = await source.getIndexLink(
      MANIFEST_REPLACEABLE,
      replaceableKey(validateHex64(pubkey, 'pubkey'), validateKind(kind)),
    );

    return eventCid ? this.readStoredEvent(eventCid) : null;
  }

  async listRecent(root: CID | null, options: ListEventsOptions = {}): Promise<StoredNostrEvent[]> {
    return this.collectEvents(
      this.collectionSourceFromManifest(await this.getManifest(root)),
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
      this.collectionSourceFromManifest(await this.getManifest(root)),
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
      this.collectionSourceFromManifest(await this.getManifest(root)),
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
      this.collectionSourceFromManifest(await this.getManifest(root)),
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
    const source = this.collectionSourceFromManifest(await this.getManifest(root));
    const eventCid = await source.getIndexLink(
      MANIFEST_PARAMETERIZED_REPLACEABLE,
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

    const entries = await this.tree.listDirectory(root);
    const getCid = (name: string): CID | null => entries.find(entry => entry.name === name)?.cid ?? null;

    return {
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
      this.collectionSourceFromManifest(await this.getManifest(root)),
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
      this.collectionSourceFromManifest(await this.getManifest(root)),
      MANIFEST_BY_KIND_TIME,
      `${validateKind(kind).toString(16).padStart(8, '0')}:`,
      options,
    );
  }

  private async collectEvents(
    source: CollectionSource,
    indexName: string,
    prefix: string,
    options: ListEventsOptions = {},
    query: NormalizedNostrEventQuery = EMPTY_NOSTR_EVENT_QUERY,
  ): Promise<StoredNostrEvent[]> {
    const events: StoredNostrEvent[] = [];
    for await (const event of this.streamEvents(source, indexName, prefix, options, query)) {
      events.push(event);
    }
    return events;
  }

  private async *streamEvents(
    source: CollectionSource,
    indexName: string,
    prefix: string,
    options: ListEventsOptions = {},
    query: NormalizedNostrEventQuery = EMPTY_NOSTR_EVENT_QUERY,
  ): AsyncGenerator<StoredNostrEvent> {
    options.signal?.throwIfAborted();
    const bounds = indexName === MANIFEST_BY_ID
      ? null
      : buildTimeRangeBounds(prefix, options.since, options.until);
    const maxParallel = options.maxParallel ?? (indexName === MANIFEST_BY_KIND_TIME_AUTHOR ? 16 : 6);
    const iterator = indexName === MANIFEST_BY_ID
      ? source.streamQueryById({ prefix, maxParallel, signal: options.signal })
      : source.streamQueryIndex(indexName, {
          start: bounds?.start,
          end: bounds?.end,
          maxParallel,
          signal: options.signal,
        });
    let emitted = 0;

    for await (const { key, cid: eventCid } of iterator) {
      options.signal?.throwIfAborted();
      const parts = indexName === MANIFEST_BY_KIND_TIME_AUTHOR ? key.split(':') : null;
      const createdAt = createdAtFromIndexKey(parts ? `${parts[1]}:${parts[3]}` : key);
      if (options.until !== undefined && createdAt > options.until) {
        continue;
      }
      if (options.since !== undefined && createdAt < options.since) {
        break;
      }

      if (parts && query.authors.length > 0 && !query.authors.includes(parts[2]!)) {
        continue;
      }
      const event = await this.tryReadStoredEvent(eventCid, options.strict);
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
    const btree = new BTree(this.store);
    const cids = await mapConcurrent(
      keys,
      concurrency,
      async (key) => await btree.getLink(indexRoot, key, { signal: options.signal }),
      options.signal,
    );
    const present = cids.filter((cid): cid is CID => cid !== null);
    const decoded = await mapConcurrent(
      present,
      concurrency,
      async (cid) => await this.tryReadStoredEvent(cid, options.strict),
      options.signal,
    );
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

  private collectionSourceFromManifest(manifest: NostrEventManifest): CollectionSource {
    return new CollectionSource(
      this.store,
      nostrEventManifestToCollectionManifest(manifest),
    );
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

    const source = this.collectionSourceFromManifest(manifest);
    const existingCid = await source.getIndexLink(slot.indexName, slot.key);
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
    return cid;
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
