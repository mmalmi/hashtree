import { CollectionSource } from '@hashtree/collection';
import { HashTree, LinkType, nhashEncode, toHex, type CID, type Hash, type Store } from '@hashtree/core';
import {
  MANIFEST_PARAMETERIZED_REPLACEABLE,
  MANIFEST_REPLACEABLE,
  NostrEventStore,
  decodeStoredNostrEventMsgpack,
  replaceableKey,
} from '../index.js';
import type { StoredNostrEvent as RawEvent } from '../events.js';
function isReplaceableEventKind(kind: number): boolean {
  return kind === 0 || kind === 3 || (kind >= 10_000 && kind < 20_000);
}
function isAddressableEventKind(kind: number): boolean {
  return kind >= 30_000 && kind < 40_000;
}
import type {
  PostSearchKindStreamOptions,
  PostSearchSnapshotReader,
} from './postSearchProjection.js';

const DEFAULT_SNAPSHOT_READ_BATCH = 16;
// Remote point traversals multiply immutable B-tree latency. Larger batches use
// a bounded request-local cache so concurrent exact lookups coalesce reads of
// shared immutable B-tree ancestors without scanning unrelated archive rows.
const REPLACEABLE_SHARED_TRAVERSAL_MIN_KEYS = 32;
const REPLACEABLE_SHARED_TRAVERSAL_CACHE_BLOCKS = 256;
const MAX_U64 = (1n << 64n) - 1n;
const HEX_64 = /^[0-9a-f]{64}$/;

export class HashtreeNostrSnapshotReader implements PostSearchSnapshotReader {
  private readonly store: Store;
  private readonly events: NostrEventStore;
  private readonly tree: HashTree;
  private readonly readBatchSize: number;
  private collectionSource: {
    root: string;
    value: ReturnType<NostrEventStore['getCollectionSource']>;
  } | null = null;
  private cachedManifest: {
    root: string;
    value: Awaited<ReturnType<NostrEventStore['getManifest']>>;
  } | null = null;

  constructor(store: Store, readBatchSize = DEFAULT_SNAPSHOT_READ_BATCH) {
    this.store = store;
    this.events = new NostrEventStore(store);
    this.tree = new HashTree({ store });
    if (!Number.isSafeInteger(readBatchSize) || readBatchSize <= 0) {
      throw new Error('Invalid post search snapshot read batch');
    }
    this.readBatchSize = readBatchSize;
  }

  async validateSnapshot(root: CID): Promise<void> {
    const manifest = await this.events.getManifest(root);
    if (!manifest.byId || !manifest.byKindTime || !manifest.replaceable) {
      throw new Error('Hashtree Nostr snapshot is missing by-id, by-kind-time, or replaceable indexes');
    }
  }

  async validateArchiveSnapshot(root: CID): Promise<void> {
    const manifest = await this.events.getManifest(root);
    if (Object.values(manifest).some((index) => index === null)) {
      throw new Error('Hashtree Nostr archive is missing an app-required event index');
    }
  }

  async getReplaceable(root: CID, pubkey: string, kind: number): Promise<RawEvent | null> {
    return await this.events.getReplaceable(root, pubkey, kind) as RawEvent | null;
  }

  async getParameterizedReplaceable(
    root: CID,
    pubkey: string,
    kind: number,
    dTag: string,
  ): Promise<RawEvent | null> {
    return await this.events.getParameterizedReplaceable(root, pubkey, kind, dTag) as RawEvent | null;
  }

  async getReplaceables(
    root: CID,
    pubkeys: readonly string[],
    kind: number,
  ): Promise<ReadonlyMap<string, RawEvent | null>> {
    const uniquePubkeys = [...new Set(pubkeys)];
    if (!Number.isInteger(kind) || kind < 0) {
      throw new Error('kind must be a non-negative integer');
    }
    for (const pubkey of uniquePubkeys) {
      if (!HEX_64.test(pubkey)) {
        throw new Error('pubkey must be a lowercase 64-character hex string');
      }
    }
    const results = new Map<string, RawEvent | null>(
      uniquePubkeys.map((pubkey) => [pubkey, null]),
    );
    if (uniquePubkeys.length === 0) {
      return results;
    }
    const source = await this.getCollectionSource(root);
    const useSharedTraversal = uniquePubkeys.length >= REPLACEABLE_SHARED_TRAVERSAL_MIN_KEYS;
    const lookupSource = useSharedTraversal
      ? new CollectionSource(
        createCoalescingReadStore(
          this.store,
          REPLACEABLE_SHARED_TRAVERSAL_CACHE_BLOCKS,
        ),
        source.manifest,
      )
      : source;
    const lookupPubkeys = useSharedTraversal ? [...uniquePubkeys].sort() : uniquePubkeys;
    const matches: Array<{ pubkey: string; cid: CID }> = [];
    let lookupCursor = 0;
    const lookup = async (): Promise<void> => {
      while (lookupCursor < lookupPubkeys.length) {
        const pubkey = lookupPubkeys[lookupCursor++];
        const cid = await lookupSource.getIndexLink(
          MANIFEST_REPLACEABLE,
          replaceableKey(pubkey, kind),
        );
        if (cid) {
          matches.push({ pubkey, cid });
        }
      }
    };
    await Promise.all(Array.from(
      { length: Math.min(this.readBatchSize, lookupPubkeys.length) },
      lookup,
    ));

    let readCursor = 0;
    const read = async (): Promise<void> => {
      while (readCursor < matches.length) {
        const { pubkey, cid } = matches[readCursor++];
        const data = await this.tree.readFile(cid);
        if (!data) {
          throw new Error('Stored Nostr event blob is missing');
        }
        results.set(pubkey, decodeStoredNostrEventMsgpack(data) as RawEvent);
      }
    };
    await Promise.all(Array.from(
      { length: Math.min(this.readBatchSize, matches.length) },
      read,
    ));
    return results;
  }

  async *streamKind(
    root: CID,
    kind: number,
    options: PostSearchKindStreamOptions = {},
  ): AsyncIterable<RawEvent> {
    const manifest = await this.getManifest(root);
    if (!manifest.byKindTime) {
      return;
    }
    const prefix = `${kind.toString(16).padStart(8, '0')}:`;
    const endPrefix = incrementPrefix(prefix);
    const afterKey = options.after ? kindCursorKey(kind, options.after) : null;
    const startKey = afterKey ?? prefix;
    yield* this.streamLinksWithPrefetch(
      streamBTreeLinksRange(this.tree, manifest.byKindTime, startKey, endPrefix),
      afterKey,
      options.shouldSkipEventId,
    );
  }

  /**
   * Stream all archived events newest-first across every kind via `by-time`,
   * using a continuous sliding window of concurrent blob reads.
   */
  async *streamByTime(
    root: CID,
    options: PostSearchKindStreamOptions = {},
  ): AsyncIterable<RawEvent> {
    const manifest = await this.getManifest(root);
    if (!manifest.byTime) {
      return;
    }
    const afterKey = options.after ? timeCursorKey(options.after) : null;
    const startKey = afterKey ?? '';
    yield* this.streamLinksWithPrefetch(
      streamBTreeLinksRange(this.tree, manifest.byTime, startKey, undefined),
      afterKey,
      options.shouldSkipEventId,
    );
  }

  /** Stream one author's events for a single kind newest-first via `by-author-kind-time`. */
  async *streamAuthorKind(
    root: CID,
    pubkey: string,
    kind: number,
    options: PostSearchKindStreamOptions = {},
  ): AsyncIterable<RawEvent> {
    const manifest = await this.getManifest(root);
    if (!manifest.byAuthorKindTime) {
      return;
    }
    const normalized = pubkey.toLowerCase();
    const prefix = `${normalized}:${kind.toString(16).padStart(8, '0')}:`;
    const endPrefix = incrementPrefix(prefix);
    const afterKey = options.after ? `${normalized}:${kindCursorKey(kind, options.after)}` : null;
    const startKey = afterKey ?? prefix;
    yield* this.streamLinksWithPrefetch(
      streamBTreeLinksRange(this.tree, manifest.byAuthorKindTime, startKey, endPrefix),
      afterKey,
      options.shouldSkipEventId,
    );
  }

  /**
   * Stream all of one author's non-excluded kinds via `by-author-kind-time`,
   * pruning excluded kind subtrees at the B-tree key level before fetching blobs.
   */
  async *streamAuthorOtherKinds(
    root: CID,
    pubkey: string,
    options: {
      excludeKinds?: ReadonlySet<number>;
      shouldSkipEventId?: (eventId: string) => boolean;
    } = {},
  ): AsyncIterable<RawEvent> {
    const manifest = await this.getManifest(root);
    if (!manifest.byAuthorKindTime) {
      return;
    }
    const normalized = pubkey.toLowerCase();
    const prefix = `${normalized}:`;
    const endPrefix = incrementPrefix(prefix);
    const excludedPrefixes = options.excludeKinds?.size
      ? new Set([...options.excludeKinds].map((k) => `${normalized}:${k.toString(16).padStart(8, '0')}:`))
      : null;
    const isExcludedPrefix = (key: string): string | null => {
      if (!excludedPrefixes || key.length < 74) {return null;}
      const p = key.slice(0, 74);
      return excludedPrefixes.has(p) ? p : null;
    };
    const filtered = async function* (
      source: AsyncIterable<{ key: string; cid: CID }>,
    ): AsyncGenerator<{ key: string; cid: CID }> {
      for await (const item of source) {
        if (isExcludedPrefix(item.key)) {continue;}
        yield item;
      }
    };
    const skipSubtree = excludedPrefixes
      ? (minKey: string, maxKey: string | undefined): boolean => {
        if (!maxKey) {return false;}
        const minExcluded = isExcludedPrefix(minKey);
        return minExcluded !== null && maxKey.startsWith(minExcluded);
      }
      : undefined;
    yield* this.streamLinksWithPrefetch(
      filtered(streamBTreeLinksRange(this.tree, manifest.byAuthorKindTime, prefix, endPrefix, skipSubtree)),
      null,
      options.shouldSkipEventId,
    );
  }

  private async getManifest(root: CID): Promise<Awaited<ReturnType<NostrEventStore['getManifest']>>> {
    const encodedRoot = nhashEncode(root);
    if (!this.cachedManifest || this.cachedManifest.root !== encodedRoot) {
      this.cachedManifest = {
        root: encodedRoot,
        value: await this.events.getManifest(root),
      };
    }
    return this.cachedManifest.value;
  }

  private async readEvent(cid: CID): Promise<RawEvent> {
    const data = await this.tree.readFile(cid);
    if (!data) {
      throw new Error('Post-search snapshot event blob is missing');
    }
    return decodeStoredNostrEventMsgpack(data) as RawEvent;
  }

  private async *streamLinksWithPrefetch(
    links: AsyncIterable<{ key: string; cid: CID }>,
    afterKey: string | null,
    shouldSkipEventId?: (eventId: string) => boolean,
  ): AsyncIterable<RawEvent> {
    const concurrency = this.readBatchSize;
    const inFlight: Array<Promise<{ ok: true; event: RawEvent } | { ok: false; error: unknown }>> = [];
    const enqueue = (cid: CID): void => {
      inFlight.push(
        this.readEvent(cid).then(
          (event) => ({ ok: true as const, event }),
          (error: unknown) => ({ ok: false as const, error }),
        ),
      );
    };
    const nextEvent = async (): Promise<RawEvent> => {
      const settled = await inFlight.shift()!;
      if (!settled.ok) {
        throw settled.error;
      }
      return settled.event;
    };

    for await (const { key, cid } of links) {
      if (afterKey && key <= afterKey) {
        continue;
      }
      if (shouldSkipEventId) {
        const lastSep = key.lastIndexOf(':');
        if (lastSep >= 0 && shouldSkipEventId(key.slice(lastSep + 1))) {
          continue;
        }
      }
      enqueue(cid);
      if (inFlight.length >= concurrency) {
        yield await nextEvent();
      }
    }
    while (inFlight.length > 0) {
      yield await nextEvent();
    }
  }

  /**
   * Stream one kind's replaceable/addressable winners in stable coordinate order.
   * This reads the immutable current-state indexes directly so archive gates can
   * accept a newer winner without pretending the superseded event still exists.
   */
  async *streamCurrentState(
    root: CID,
    kind: number,
  ): AsyncIterable<{ coordinate: string; event: RawEvent }> {
    const replaceable = isReplaceableEventKind(kind);
    const addressable = isAddressableEventKind(kind);
    if (!replaceable && !addressable) {
      throw new Error(`Kind ${kind} does not have a current-state coordinate`);
    }
    const source = await this.getCollectionSource(root);
    const indexName = replaceable ? MANIFEST_REPLACEABLE : MANIFEST_PARAMETERIZED_REPLACEABLE;
    const kindHex = kind.toString(16).padStart(8, '0');
    let batch: Array<{ coordinate: string; cid: CID }> = [];
    const readBatch = async (): Promise<Array<{ coordinate: string; event: RawEvent }>> => {
      const result = await Promise.all(batch.map(async ({ coordinate, cid }) => {
        const data = await this.tree.readFile(cid);
        if (!data) {
          throw new Error('Nostr current-state event blob is missing');
        }
        return { coordinate, event: decodeStoredNostrEventMsgpack(data) as RawEvent };
      }));
      batch = [];
      return result;
    };

    for await (const { key, cid } of source.streamQueryIndex(indexName, { prefix: '' })) {
      const firstSeparator = key.indexOf(':');
      const secondSeparator = key.indexOf(':', firstSeparator + 1);
      const indexedKind = secondSeparator < 0
        ? key.slice(firstSeparator + 1)
        : key.slice(firstSeparator + 1, secondSeparator);
      if (indexedKind !== kindHex) {
        continue;
      }
      const pubkey = key.slice(0, firstSeparator);
      if (!HEX_64.test(pubkey)
        || firstSeparator !== 64
        || (replaceable && secondSeparator >= 0)
        || (addressable && secondSeparator < 0)) {
        throw new Error(`Kind ${kind} current-state index has a malformed coordinate`);
      }
      const dTag = addressable ? key.slice(secondSeparator + 1) : '';
      batch.push({ coordinate: `${kind}:${pubkey}:${dTag}`, cid });
      if (batch.length < this.readBatchSize) {
        continue;
      }
      for (const entry of await readBatch()) {
        yield entry;
      }
    }
    for (const entry of await readBatch()) {
      yield entry;
    }
  }

  private getCollectionSource(root: CID): ReturnType<NostrEventStore['getCollectionSource']> {
    const encodedRoot = nhashEncode(root);
    if (!this.collectionSource || this.collectionSource.root !== encodedRoot) {
      this.collectionSource = {
        root: encodedRoot,
        value: this.events.getCollectionSource(root),
      };
    }
    return this.collectionSource.value;
  }
}

function createCoalescingReadStore(store: Store, maxBlocks: number): Store {
  const reads = new Map<string, { promise: Promise<Uint8Array | null>; claimed: boolean }>();

  return {
    put: async (hash, data) => await store.put(hash, data),
    get: async (hash: Hash): Promise<Uint8Array | null> => {
      const key = toHex(hash);
      let entry = reads.get(key);
      if (entry) {
        reads.delete(key);
        reads.set(key, entry);
      } else {
        const created = {
          claimed: false,
          promise: Promise.resolve<Uint8Array | null>(null),
        };
        created.promise = store.get(hash).catch((error: unknown) => {
          if (reads.get(key) === created) {
            reads.delete(key);
          }
          throw error;
        });
        reads.set(key, created);
        while (reads.size > maxBlocks) {
          const oldest = reads.keys().next().value;
          if (oldest === undefined) {
            break;
          }
          reads.delete(oldest);
        }
        entry = created;
      }
      const data = await entry.promise;
      if (!data) {
        return null;
      }
      if (!entry.claimed) {
        entry.claimed = true;
        return data;
      }
      return new Uint8Array(data);
    },
    has: async (hash) => await store.has(hash),
    delete: async (hash) => await store.delete(hash),
    ...(store.watch ? {
      watch: (hash: Hash, callback: (data: Uint8Array) => void) => (
        store.watch!(hash, callback)
      ),
    } : {}),
  };
}

function kindCursorKey(
  kind: number,
  cursor: NonNullable<PostSearchKindStreamOptions['after']>,
): string {
  return `${kind.toString(16).padStart(8, '0')}:${timeCursorKey(cursor)}`;
}

function timeCursorKey(
  cursor: NonNullable<PostSearchKindStreamOptions['after']>,
): string {
  if (!Number.isSafeInteger(cursor.createdAt)
    || cursor.createdAt < 0
    || !HEX_64.test(cursor.eventId)) {
    throw new Error('Invalid post search cursor');
  }
  const timestamp = (MAX_U64 - BigInt(cursor.createdAt)).toString(16).padStart(16, '0');
  return `${timestamp}:${cursor.eventId}`;
}

async function* streamBTreeLinksRange(
  tree: HashTree,
  node: CID,
  startKey: string,
  endKey: string | undefined,
  shouldSkipSubtree?: (minKey: string, maxKey: string | undefined) => boolean,
): AsyncGenerator<{ key: string; cid: CID }> {
  const entries = await tree.listDirectory(node);
  const isLeaf = entries.length === 0 || entries.some((entry) => entry.type !== LinkType.Dir);
  const sorted = entries
    .map((entry) => ({ entry, key: unescapeBTreeKey(entry.name) }))
    .sort((left, right) => compareBTreeKeys(left.key, right.key));
  if (isLeaf) {
    for (const { entry, key } of sorted) {
      if (entry.type !== LinkType.File) {
        continue;
      }
      if (compareBTreeKeys(key, startKey) < 0) {
        continue;
      }
      if (endKey !== undefined && compareBTreeKeys(key, endKey) >= 0) {
        return;
      }
      yield { key, cid: entry.cid };
    }
    return;
  }
  for (let index = 0; index < sorted.length; index += 1) {
    const { entry: child, key: childMinKey } = sorted[index]!;
    const childMaxKey = index < sorted.length - 1
      ? sorted[index + 1]!.key
      : undefined;
    if (childMaxKey !== undefined && compareBTreeKeys(childMaxKey, startKey) <= 0) {
      continue;
    }
    if (endKey !== undefined && compareBTreeKeys(childMinKey, endKey) >= 0) {
      return;
    }
    if (shouldSkipSubtree?.(childMinKey, childMaxKey)) {
      continue;
    }
    yield* streamBTreeLinksRange(tree, child.cid, startKey, endKey, shouldSkipSubtree);
  }
}

function unescapeBTreeKey(name: string): string {
  if (!name.includes('%')) return name;
  return name.replace(/%2F/gi, '/').replace(/%00/gi, '\0').replace(/%25/g, '%');
}

function incrementPrefix(prefix: string): string | undefined {
  if (prefix.length === 0) {
    return undefined;
  }
  const lastCode = prefix.charCodeAt(prefix.length - 1);
  return prefix.slice(0, -1) + String.fromCharCode(lastCode + 1);
}

function compareBTreeKeys(left: string, right: string): number {
  if (left === right) {
    return 0;
  }
  return left < right ? -1 : 1;
}
