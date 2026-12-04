import { describe, expect, it } from 'vitest';
import { HashTree, MemoryStore, sha256, toHex } from '@hashtree/core';
import { loadCollectionManifestMetadata } from '@hashtree/collection';
import {
  COLLECTION_MANIFEST_METADATA_FILE,
  decodeStoredNostrEventMsgpack,
  encodeStoredNostrEventMsgpack,
  NostrEventStore,
  type StoredNostrEvent,
} from '../src/index.js';

async function makeEvent(
  overrides: Partial<Omit<StoredNostrEvent, 'id'>> & { id?: string } = {}
): Promise<StoredNostrEvent> {
  const pubkey = overrides.pubkey ?? '1'.repeat(64);
  const createdAt = overrides.created_at ?? 1_700_000_000;
  const kind = overrides.kind ?? 1;
  const tags = overrides.tags ?? [];
  const content = overrides.content ?? 'hello world';
  const idPayload = JSON.stringify([0, pubkey, createdAt, kind, tags, content]);
  const id = overrides.id ?? toHex(await sha256(new TextEncoder().encode(idPayload)));

  return {
    id,
    pubkey,
    created_at: createdAt,
    kind,
    tags,
    content,
    sig: overrides.sig ?? '2'.repeat(128),
  };
}

describe('NostrEventStore', () => {
  it('encodes deterministically and decodes full events', async () => {
    const store = new NostrEventStore(new MemoryStore());
    const event = await makeEvent({
      kind: 7,
      content: 'deterministic payload',
      tags: [['e', 'a'.repeat(64)], ['p', 'b'.repeat(64)]],
      sig: '3'.repeat(128),
    });

    const encodedA = store.encodeEvent(event);
    const encodedB = store.encodeEvent({ ...event });

    expect(encodedA).toEqual(encodedB);
    expect(store.decodeEvent(encodedA)).toEqual(event);
    expect(decodeStoredNostrEventMsgpack(encodeStoredNostrEventMsgpack(event))).toEqual(event);
  });

  it('stores events by id and exposes manifest roots', async () => {
    const store = new NostrEventStore(new MemoryStore());
    const event = await makeEvent();

    const root = await store.add(null, event);
    const manifest = await store.getManifest(root);

    expect(manifest.byId).not.toBeNull();
    expect(manifest.byAuthorTime).not.toBeNull();
    expect(manifest.byAuthorKindTime).not.toBeNull();
    expect(manifest.byKindTime).not.toBeNull();
    expect(manifest.byKindTimeAuthor).not.toBeNull();

    await expect(store.getById(root, event.id)).resolves.toEqual(event);
    await expect(store.getById(root, 'f'.repeat(64))).resolves.toBeNull();
  });

  it('treats repeated immutable event ids as idempotent across indexed writes and reopening', async () => {
    const blocks = new MemoryStore();
    const store = new NostrEventStore(blocks);
    for (const kind of [1, 7368, 30064]) {
      const event = await makeEvent({ kind, tags: [['d', 'duplicate'], ['p', 'a'.repeat(64)]] });
      const root = await store.add(null, event);
      const duplicateRoot = await new NostrEventStore(blocks).add(root, structuredClone(event));
      expect(duplicateRoot).toEqual(root);
      await expect(store.getById(duplicateRoot, event.id)).resolves.toEqual(event);
      await expect(store.listByAuthorAndKind(duplicateRoot, event.pubkey, kind)).resolves.toEqual([event]);
    }
  });

  it('exposes only the by-id manifest key', async () => {
    const backing = new MemoryStore();
    const store = new NostrEventStore(backing);
    const tree = new HashTree({ store: backing });
    const event = await makeEvent();

    const root = await store.add(null, event);
    const entries = await tree.listDirectory(root);
    const names = entries.map(entry => entry.name);

    expect(names).toContain('by-id');
    expect(names).not.toContain('events_by_id');
  });

  it('publishes shared collection manifest metadata alongside event indexes', async () => {
    const backing = new MemoryStore();
    const store = new NostrEventStore(backing);
    const tree = new HashTree({ store: backing });
    const event = await makeEvent();

    const root = await store.add(null, event);
    const entries = await tree.listDirectory(root);

    expect(entries.map((entry) => entry.name)).toContain(COLLECTION_MANIFEST_METADATA_FILE);
    await expect(loadCollectionManifestMetadata(backing, root)).resolves.toEqual({
      version: 1,
      schemaVersion: 1,
      publishedSchema: {
        itemFormat: 'nostr/event@1',
        projectionFormat: 'hashtree/nostr-event-index@1',
      },
    });
  });

  it('lists author feeds newest first', async () => {
    const store = new NostrEventStore(new MemoryStore());
    const author = 'a'.repeat(64);
    const otherAuthor = 'b'.repeat(64);
    const older = await makeEvent({ pubkey: author, created_at: 10, content: 'older', kind: 1 });
    const newest = await makeEvent({ pubkey: author, created_at: 30, content: 'newest', kind: 1 });
    const middle = await makeEvent({ pubkey: author, created_at: 20, content: 'middle', kind: 7 });
    const other = await makeEvent({ pubkey: otherAuthor, created_at: 40, content: 'other', kind: 1 });

    let root = await store.add(null, older);
    root = await store.add(root, newest);
    root = await store.add(root, middle);
    root = await store.add(root, other);

    await expect(store.listByAuthor(root, author)).resolves.toEqual([newest, middle, older]);
    await expect(store.listByAuthorAndKind(root, author, 1)).resolves.toEqual([newest, older]);
    await expect(store.listByKind(root, 1)).resolves.toEqual([other, newest, older]);
    await expect(store.listRecent(root, { limit: 3 })).resolves.toEqual([other, newest, middle]);
    await expect(store.listRecent(root, { since: 20, until: 40 })).resolves.toEqual([
      other,
      newest,
      middle,
    ]);
  });

  it('queries feeds with hashtree-side filter planning instead of app-side index glue', async () => {
    const store = new NostrEventStore(new MemoryStore());
    const author = 'a'.repeat(64);
    const otherAuthor = 'b'.repeat(64);
    const older = await makeEvent({
      pubkey: author,
      created_at: 10,
      content: 'older tagged',
      tags: [['t', 'nostr']],
    });
    const newest = await makeEvent({
      pubkey: author,
      created_at: 30,
      content: 'newest tagged',
      tags: [['t', 'hashtree']],
    });
    const other = await makeEvent({
      pubkey: otherAuthor,
      created_at: 40,
      content: 'other tagged',
      tags: [['t', 'nostr']],
    });

    let root = await store.add(null, older);
    root = await store.add(root, newest);
    root = await store.add(root, other);

    await expect(store.query(root, { authors: author, kinds: 1 })).resolves.toEqual([newest, older]);
    await expect(store.query(root, { authors: [author, otherAuthor], kinds: 1 })).resolves.toEqual([
      other,
      newest,
      older,
    ]);
    await expect(store.query(root, { tags: { t: 'nostr' } })).resolves.toEqual([other, older]);
    await expect(store.query(root, { ids: [older.id, newest.id] }, { limit: 1 })).resolves.toEqual([newest]);
  });

  it('applies limits after residual query predicates', async () => {
    const store = new NostrEventStore(new MemoryStore());
    const author = 'a'.repeat(64);
    const matching = await makeEvent({
      pubkey: author,
      created_at: 10,
      kind: 1,
      tags: [['t', 'wanted']],
    });
    const newerNonMatching = await makeEvent({
      pubkey: author,
      created_at: 20,
      kind: 1,
      tags: [['t', 'other']],
    });

    const root = await store.build(null, [matching, newerNonMatching]);

    await expect(store.query(root, {
      authors: author,
      kinds: 1,
      tags: { t: 'wanted' },
    }, { limit: 1 })).resolves.toEqual([matching]);
  });

  it('reads tagged reactions without scanning unrelated posts or reactions', async () => {
    const backing = new MemoryStore();
    const writer = new NostrEventStore(backing);
    const target = 'a'.repeat(64);
    const matching = await makeEvent({ kind: 7, created_at: 1, tags: [['e', target]] });
    let root = await writer.add(null, matching);
    for (let i = 0; i < 64; i++) {
      root = await writer.add(root, await makeEvent({
        kind: i % 2 ? 7 : 1, created_at: i + 2, tags: [['e', 'b'.repeat(64)]],
      }));
    }
    let reads = 0;
    const reader = new NostrEventStore({
      get: async hash => { reads++; return backing.get(hash); },
      put: backing.put.bind(backing), has: backing.has.bind(backing), delete: backing.delete.bind(backing),
    });
    for (const query of [
      { kinds: [1, 7], tags: { e: target } },
      { authors: [matching.pubkey], kinds: [7], tags: { e: target } },
    ]) {
      reads = 0;
      expect(await reader.query(root, query, { limit: 600, strict: true })).toEqual([matching]);
      expect(reads).toBeLessThan(20);
    }
  });

  it('bounds a many-author feed by its page size instead of reading a page per author', async () => {
    const backing = new MemoryStore();
    const writer = new NostrEventStore(backing);
    const authors = Array.from({ length: 24 }, (_, i) => (i + 1).toString(16).padStart(64, '0'));
    const events = await Promise.all(authors.flatMap((pubkey, i) =>
      Array.from({ length: 4 }, (_, j) => makeEvent({ pubkey, kind: 1, created_at: i * 4 + j })),
    ));
    const unrelated = await Promise.all(Array.from({ length: 32 }, (_, i) =>
      makeEvent({ pubkey: 'f'.repeat(64), created_at: 1000 + i }),
    ));
    const root = await writer.build(null, [...events, ...unrelated]);
    let reads = 0;
    const reader = new NostrEventStore({
      get: async hash => { reads++; return backing.get(hash); },
      put: backing.put.bind(backing), has: backing.has.bind(backing), delete: backing.delete.bind(backing),
    });
    const result = await reader.query(root, { authors, kinds: [1, 6] }, { limit: 8, since: 10, until: 1100, strict: true });
    expect(result).toEqual(events.sort((a, b) => b.created_at - a.created_at).slice(0, 8));
    expect(reads).toBeLessThan(30);
  });

  it('streams planned queries for direct per-author lookups', async () => {
    const store = new NostrEventStore(new MemoryStore());
    const author = 'f'.repeat(64);
    const older = await makeEvent({ pubkey: author, created_at: 10, content: 'older' });
    const newer = await makeEvent({ pubkey: author, created_at: 20, content: 'newer' });

    let root = await store.add(null, older);
    root = await store.add(root, newer);

    const streamed: StoredNostrEvent[] = [];
    for await (const event of store.streamQuery(root, { authors: author, kinds: 1 }, { limit: 1 })) {
      streamed.push(event);
    }

    expect(streamed).toEqual([newer]);
  });

  it('indexes hashtag tags case-insensitively for search', async () => {
    const store = new NostrEventStore(new MemoryStore());
    const author = 'a'.repeat(64);
    const older = await makeEvent({
      pubkey: author,
      created_at: 10,
      content: 'older tagged',
      tags: [['t', 'nostr']],
    });
    const newer = await makeEvent({
      pubkey: author,
      created_at: 20,
      content: 'newer tagged',
      tags: [['t', 'Hashtree'], ['t', 'nostr']],
    });

    let root = await store.add(null, older);
    root = await store.add(root, newer);

    await expect(store.listByTag(root, 't', 'nostr')).resolves.toEqual([newer, older]);
    await expect(store.listByTag(root, 't', 'hashtree')).resolves.toEqual([newer]);
  });

  it('tracks the latest replaceable event for an author and kind', async () => {
    const store = new NostrEventStore(new MemoryStore());
    const author = 'c'.repeat(64);
    const first = await makeEvent({ pubkey: author, kind: 0, created_at: 50, content: 'first profile' });
    const latest = await makeEvent({ pubkey: author, kind: 0, created_at: 60, content: 'latest profile' });

    let root = await store.add(null, first);
    root = await store.add(root, latest);

    await expect(store.getReplaceable(root, author, 0)).resolves.toEqual(latest);
  });

  it('tracks the latest parameterized replaceable event using d tags and event id tie-breaks', async () => {
    const author = 'd'.repeat(64);
    const first = await makeEvent({
      pubkey: author,
      kind: 30_023,
      created_at: 70,
      content: 'draft alpha',
      tags: [['d', 'article-1']],
    });
    const second = await makeEvent({
      pubkey: author,
      kind: 30_023,
      created_at: 70,
      content: 'draft omega',
      tags: [['d', 'article-1']],
    });
    const lowest = first.id < second.id ? first : second;
    const highest = lowest === first ? second : first;

    const highFirstStore = new NostrEventStore(new MemoryStore());
    let highFirstRoot = await highFirstStore.add(null, highest);
    highFirstRoot = await highFirstStore.add(highFirstRoot, lowest);

    const lowFirstStore = new NostrEventStore(new MemoryStore());
    let lowFirstRoot = await lowFirstStore.add(null, lowest);
    lowFirstRoot = await lowFirstStore.add(lowFirstRoot, highest);

    await expect(
      highFirstStore.getParameterizedReplaceable(highFirstRoot, author, 30_023, 'article-1')
    ).resolves.toEqual(lowest);
    await expect(
      lowFirstStore.getParameterizedReplaceable(lowFirstRoot, author, 30_023, 'article-1')
    ).resolves.toEqual(lowest);
    expect(highFirstRoot).toEqual(lowFirstRoot);
  });

  it('reads an addressable event whose d-tag value is empty', async () => {
    const store = new NostrEventStore(new MemoryStore());
    const author = 'd'.repeat(64);
    const event = await makeEvent({
      pubkey: author,
      kind: 30_023,
      created_at: 75,
      content: 'default article',
      tags: [['d', '']],
    });

    const root = await store.add(null, event);

    await expect(store.getParameterizedReplaceable(root, author, 30_023, '')).resolves.toEqual(event);
  });

  it('builds the same replaceable index root with the lowest same-second id in either order', async () => {
    const author = 'e'.repeat(64);
    const first = await makeEvent({
      pubkey: author,
      kind: 0,
      created_at: 80,
      content: 'profile alpha',
    });
    const second = await makeEvent({
      pubkey: author,
      kind: 0,
      created_at: 80,
      content: 'profile omega',
    });
    const lowest = first.id < second.id ? first : second;
    const highest = lowest === first ? second : first;

    const highFirstStore = new NostrEventStore(new MemoryStore());
    const highFirstRoot = await highFirstStore.build(null, [highest, lowest]);
    const lowFirstStore = new NostrEventStore(new MemoryStore());
    const lowFirstRoot = await lowFirstStore.build(null, [lowest, highest]);

    expect(highFirstRoot).not.toBeNull();
    expect(highFirstRoot).toEqual(lowFirstRoot);
    await expect(highFirstStore.getReplaceable(highFirstRoot, author, 0)).resolves.toEqual(lowest);
    await expect(lowFirstStore.getReplaceable(lowFirstRoot, author, 0)).resolves.toEqual(lowest);
  });

  it('builds deterministic roots from unordered event sets', async () => {
    const store = new NostrEventStore(new MemoryStore());
    const author = 'a'.repeat(64);
    const older = await makeEvent({ pubkey: author, created_at: 10, content: 'older', kind: 1 });
    const newer = await makeEvent({ pubkey: author, created_at: 20, content: 'newer', kind: 1 });
    const profile = await makeEvent({
      pubkey: author,
      created_at: 30,
      content: 'profile',
      kind: 0,
      sig: '3'.repeat(128),
    });

    const built = await store.build(null, [profile, older, newer]);

    let incremental = await store.add(null, older);
    incremental = await store.add(incremental, newer);
    incremental = await store.add(incremental, profile);

    expect(built).toEqual(incremental);
  });

  it('seeks time ranges directly, merges dense kinds ahead of sparse kinds, and supports signal cancellation', async () => {
    const backing = new MemoryStore();
    const writer = new NostrEventStore(backing);
    const followed = 'a'.repeat(64);
    const other = 'b'.repeat(64);

    const events: StoredNostrEvent[] = [];
    // Recent dense kind-1 posts by followed author
    for (let i = 0; i < 6; i += 1) {
      events.push(await makeEvent({
        pubkey: followed,
        kind: 1,
        created_at: 2_000 - i * 10,
        content: `followed-${i}`,
      }));
    }
    // Many sparse kind-20 posts by unrelated authors older in history
    for (let i = 0; i < 80; i += 1) {
      events.push(await makeEvent({
        pubkey: other,
        kind: 20,
        created_at: 1_500 - i * 10,
        content: `other-media-${i}`,
      }));
    }
    // One ancient kind-20 post by followed author
    events.push(await makeEvent({
      pubkey: followed,
      kind: 20,
      created_at: 100,
      content: 'ancient-followed-media',
    }));
    // Replaceable metadata event
    events.push(await makeEvent({
      pubkey: followed,
      kind: 0,
      created_at: 1_999,
      content: JSON.stringify({ name: 'Followed' }),
    }));

    const root = await writer.build(null, events);
    expect(root).not.toBeNull();

    // Multi-author bounded query (>=12 authors -> byKindTimeAuthor) returns dense kind-1 posts
    // without waiting on sparse kind-20 history.
    const authors = [
      followed,
      ...Array.from({ length: 15 }, (_, i) => (i + 1).toString(16).padStart(64, 'c')),
    ];
    const page1 = await writer.query(root, { authors, kinds: [1, 20] }, { limit: 4 });
    expect(page1.map((e) => e.content)).toEqual(['followed-0', 'followed-1', 'followed-2', 'followed-3']);

    // Direct time-range seek via until skips newer posts accurately.
    const page2 = await writer.query(root, { authors, kinds: [1, 20] }, { until: 1_960, limit: 3 });
    expect(page2.map((e) => e.content)).toEqual(['followed-4', 'followed-5', 'ancient-followed-media']);

    // Replaceable point lookup without until resolves cleanly.
    const profiles = await writer.query(root, { authors: [followed], kinds: [0] }, { limit: 1 });
    expect(profiles).toHaveLength(1);
    expect(profiles[0]?.kind).toBe(0);

    // Concurrent by-id point lookup preserves newest-first order.
    const byIds = await writer.query(root, { ids: [events[5]!.id, events[0]!.id, events[2]!.id] });
    expect(byIds.map((e) => e.content)).toEqual(['followed-0', 'followed-2', 'followed-5']);

    // Pre-aborted signal cancels cleanly.
    const ac = new AbortController();
    ac.abort(new Error('query-aborted'));
    await expect(writer.query(root, { authors, kinds: [1] }, { limit: 4, signal: ac.signal }))
      .rejects.toThrow('query-aborted');
  });

  it('reuses cached manifests and wave-batches replaceable/id lookups and concurrent tag scans', async () => {
    const backing = new MemoryStore();
    const writer = new NostrEventStore(backing);
    const events: StoredNostrEvent[] = [];
    const targetId = 'e'.repeat(64);
    const authors = Array.from({ length: 24 }, (_, i) => (i + 1).toString(16).padStart(64, 'a'));

    for (let i = 0; i < authors.length; i += 1) {
      events.push(await makeEvent({
        pubkey: authors[i]!,
        kind: 0,
        created_at: 2_000 + i,
        content: JSON.stringify({ name: `user-${i}` }),
      }));
      events.push(await makeEvent({
        pubkey: authors[i]!,
        kind: 1,
        created_at: 3_000 + i,
        tags: [['e', targetId]],
        content: `reply-${i}`,
      }));
    }

    const root = (await writer.build(null, events))!;

    let gets = 0;
    const uniqueHashes = new Set<string>();
    const countedStore = {
      put: backing.put.bind(backing),
      has: backing.has.bind(backing),
      delete: backing.delete.bind(backing),
      get: async (hash: Uint8Array) => {
        gets += 1;
        uniqueHashes.add(Buffer.from(hash).toString('hex'));
        return backing.get(hash);
      },
    };
    const reader = new NostrEventStore(countedStore);

    // Cold batched replaceable profile query visits each manifest/index/event blob once.
    const profiles = await reader.query(root, { authors, kinds: [0] });
    expect(profiles).toHaveLength(authors.length);
    expect(gets).toBe(uniqueHashes.size);

    // Warm repeat query reuses manifest + B-tree node cache and reads only the 24 event blobs.
    gets = 0;
    const warmProfiles = await reader.query(root, { authors, kinds: [0] });
    expect(warmProfiles.map((e) => e.id)).toEqual(profiles.map((e) => e.id));
    expect(gets).toBe(authors.length);

    // Concurrent tag listing preserves exact newest-first ordering and limit.
    const replies = await reader.listByTag(root, 'e', targetId, { limit: 10 });
    expect(replies).toHaveLength(10);
    expect(replies.map((e) => e.content)).toEqual(
      Array.from({ length: 10 }, (_, idx) => `reply-${authors.length - 1 - idx}`),
    );
  });
});
