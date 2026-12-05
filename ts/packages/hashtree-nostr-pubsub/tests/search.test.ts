import { afterEach, describe, expect, it } from 'vitest';
import { WebSocketServer, type WebSocket } from 'ws';
import { MemoryStore, nhashEncode, toHex } from '@hashtree/core';
import { buildPostSearchV5RoutedBaseRun } from '@hashtree/index';
import {
  createEnrichedPostSearchDocument,
  NostrEventStore,
  POST_SEARCH_ENRICHED_FIELDS,
  writePostSearchV5RoutedCatalog,
} from '@hashtree/nostr';
import { finalizeEvent, generateSecretKey, type Event, type Filter } from 'nostr-tools';
import { matchFilters } from 'nostr-tools/filter';
import {
  createNostrRuntime,
  HashtreeNostrEventReader,
  HashtreeNostrUnsupportedSearchError,
  parseNip50SearchQuery,
} from '../src/index.js';

const closeCallbacks: Array<() => Promise<void>> = [];
afterEach(async () => {
  while (closeCallbacks.length) await closeCallbacks.pop()!();
});

async function buildTestSearchCatalog(store: MemoryStore, publisherPubkey: string, events: Event[]) {
  const docs = events.map((event) => createEnrichedPostSearchDocument(event));
  const run = await buildPostSearchV5RoutedBaseRun(store, docs, {
    maxDocuments: 100,
    fields: POST_SEARCH_ENRICHED_FIELDS,
  });
  const kinds = [...new Set(events.map((e) => e.kind))].sort((a, b) => a - b);
  const since = Math.min(...events.map((e) => e.created_at));
  const until = Math.max(...events.map((e) => e.created_at));
  const sourceEventRoot = nhashEncode({ hash: new Uint8Array(32).fill(0x11) });
  const pageCount = run.manifest.branches.documents.pageCount
    + (run.manifest.branches.postings?.pageCount ?? 0)
    + (run.manifest.branches.terms?.pageCount ?? 0);
  const catalog = await writePostSearchV5RoutedCatalog(store, {
    publisherId: publisherPubkey,
    generatedAt: until + 10,
    batchSize: 100,
    source: {
      eventRoot: sourceEventRoot,
      projection: 'nostr-visible-posts@1',
      coverage: {
        eventCount: events.length,
        kinds,
        since,
        until,
      },
    },
    runs: [{
      root: run.root,
      level: 0,
      oldestBatch: 0,
      newestBatchExclusive: 1,
      documentCount: run.manifest.documentCount,
      postingCount: run.manifest.postingCount,
      postingPartCount: run.manifest.postingPartCount,
      termCount: run.manifest.termCount,
      storedValueCount: run.manifest.storedValueCount,
      tokenOccurrenceCount: run.manifest.tokenOccurrenceCount,
      pageCount,
      reachableNodeCount: run.manifest.reachableNodeCount,
      kinds,
      since,
      until,
    }],
  });
  return catalog.root;
}

async function startSearchRelay(events: Event[]) {
  const server = new WebSocketServer({ host: '127.0.0.1', port: 0 });
  await new Promise<void>((resolve) => server.once('listening', resolve));
  const address = server.address();
  if (!address || typeof address === 'string') throw new Error('Expected TCP');
  server.on('connection', (socket: WebSocket) => {
    socket.on('message', (data) => {
      const [type, id, ...filters] = JSON.parse(data.toString()) as [string, string, ...Filter[]];
      if (type !== 'REQ') return;
      const stripped = filters.map((filter) => {
        const copy = { ...filter };
        delete copy.search;
        return copy;
      });
      for (const event of events) {
        const matches = filters.some((filter, idx) => {
          if (!matchFilters([stripped[idx]!], event)) return false;
          if (!filter.search) return true;
          return event.content.toLowerCase().includes(filter.search.toLowerCase());
        });
        if (matches) socket.send(JSON.stringify(['EVENT', id, event]));
      }
      socket.send(JSON.stringify(['EOSE', id]));
    });
  });
  closeCallbacks.push(async () => {
    for (const client of server.clients) client.terminate();
    await new Promise<void>((resolve) => server.close(() => resolve()));
  });
  return `ws://127.0.0.1:${address.port}/`;
}

describe('parseNip50SearchQuery', () => {
  it('parses sort and operator extensions while preserving phrases and hashtags', () => {
    expect(parseNip50SearchQuery('bitcoin #btc sort:latest')).toEqual({
      lexicalQuery: 'bitcoin #btc',
      sort: 'latest',
      operator: undefined,
    });
    expect(parseNip50SearchQuery('"sort:latest" hashtree operator:or')).toEqual({
      lexicalQuery: '"sort:latest" hashtree',
      sort: 'relevance',
      operator: 'or',
    });
    expect(parseNip50SearchQuery('  sort:latest  ')).toBeNull();
  });
});

describe('HashtreeNostrEventReader NIP-50 search', () => {
  it('keeps rejecting filter.search when searchRoots is not configured', async () => {
    const reader = new HashtreeNostrEventReader({
      store: new MemoryStore(),
      roots: null,
    });
    await expect(reader.query([{ search: 'bitcoin' }]))
      .rejects.toBeInstanceOf(HashtreeNostrUnsupportedSearchError);
  });

  it('answers standard NIP-50 filters with kinds, authors, tags, stemming, and sort:latest', async () => {
    const store = new MemoryStore();
    const aliceKey = generateSecretKey();
    const bobKey = generateSecretKey();

    const note1 = finalizeEvent({
      kind: 1,
      created_at: 1_700_000_100,
      tags: [['t', 'btc']],
      content: 'Bitcoin lightning channels make payments instant #btc',
    }, aliceKey);
    const note2 = finalizeEvent({
      kind: 1,
      created_at: 1_700_000_200,
      tags: [],
      content: 'Content addressed hashtree indexing in TypeScript and Rust',
    }, bobKey);
    const note3 = finalizeEvent({
      kind: 1,
      created_at: 1_700_000_400,
      tags: [],
      content: 'Short bitcoin update today',
    }, bobKey);
    const article = finalizeEvent({
      kind: 30023,
      created_at: 1_700_000_300,
      tags: [['d', 'ln-spec'], ['title', 'Lightning Specification']],
      content: 'Bitcoin lightning protocol specification deep dive',
    }, aliceKey);

    const searchRoot = await buildTestSearchCatalog(store, note1.pubkey, [note1, note2, note3, article]);
    const eventRoot = await new NostrEventStore(store).build(null, [note1, note2, note3, article]);

    const reader = new HashtreeNostrEventReader({
      store,
      roots: eventRoot,
      searchRoots: searchRoot,
    });

    // 1. Standard NIP-50 kind + keyword filter
    const notes = await reader.query([{ search: 'bitcoin lightning', kinds: [1], limit: 5 }]);
    expect(notes.complete).toBe(true);
    expect(notes.events[0]?.event.id).toBe(note1.id);

    // 2. Standard NIP-50 author + #t hashtag filter
    const tagged = await reader.query([{ search: 'lightning', authors: [note1.pubkey], '#t': ['btc'] }]);
    expect(tagged.events.map((e) => e.event.id)).toEqual([note1.id]);

    // 3. Stemmed query ("indexes" matches "indexing")
    const stemmed = await reader.query([{ search: 'hashtree indexes', limit: 5 }]);
    expect(stemmed.events.map((e) => e.event.id)).toEqual([note2.id]);

    // 4. NIP-50 sort:latest orders newest first
    const latest = await reader.query([{ search: 'bitcoin sort:latest', kinds: [1], limit: 5 }]);
    expect(latest.events.map((e) => e.event.id)).toEqual([note3.id, note1.id]);

    // 5. Mixed search + standard author filter queries both lanes and deduplicates
    const mixed = await reader.query([
      { search: 'hashtree indexes', limit: 5 },
      { authors: [note1.pubkey], kinds: [30023], limit: 5 },
    ]);
    expect(mixed.events.map((e) => e.event.id).sort()).toEqual([note2.id, article.id].sort());
  });

  it('discovers public nostr-post-search in createNostrRuntime and combines with relay search', async () => {
    const store = new MemoryStore();
    const publisherKey = generateSecretKey();
    const aliceKey = generateSecretKey();

    const catalogOnly = finalizeEvent({
      kind: 1,
      created_at: 1_700_000_100,
      tags: [],
      content: 'Decentralized hashtree indexing over Nostr archives',
    }, aliceKey);
    const relayOnly = finalizeEvent({
      kind: 1,
      created_at: 1_700_000_200,
      tags: [],
      content: 'Fresh relay hashtree announcement',
    }, aliceKey);

    const searchRoot = await buildTestSearchCatalog(store, catalogOnly.pubkey, [catalogOnly]);
    const searchAnnouncement = finalizeEvent({
      kind: 30064,
      created_at: 1_700_000_300,
      content: '',
      tags: [
        ['d', 'nostr-post-search'],
        ['l', 'hashtree'],
        ['l', 'iris-social-post-search'],
        ['hash', toHex(searchRoot.hash)],
      ],
    }, publisherKey);

    const relayUrl = await startSearchRelay([searchAnnouncement, relayOnly]);
    const runtime = createNostrRuntime({
      relays: [relayUrl],
      indexStore: store,
      additionalIndexAuthors: [searchAnnouncement.pubkey],
    });
    closeCallbacks.push(() => runtime.close());

    const result = await runtime.query([{ search: 'hashtree', kinds: [1], limit: 10 }]);
    expect(result.events.map((event) => event.id).sort()).toEqual(
      [catalogOnly.id, relayOnly.id].sort(),
    );
  });

  it('reuses cached routed search catalog across repeated reader NIP-50 queries', async () => {
    const backing = new MemoryStore();
    let getCount = 0;
    const countedStore = {
      put: (h: Uint8Array, d: Uint8Array) => backing.put(h, d),
      get: (h: Uint8Array) => {
        getCount += 1;
        return backing.get(h);
      },
      has: (h: Uint8Array) => backing.has(h),
      delete: (h: Uint8Array) => backing.delete(h),
    };
    const sk = generateSecretKey();
    const note = finalizeEvent({
      kind: 1,
      created_at: 1_700_000_100,
      tags: [],
      content: 'Cached routed search catalog test note about hashtree',
    }, sk);
    const searchRoot = await buildTestSearchCatalog(backing, note.pubkey, [note]);
    const reader = new HashtreeNostrEventReader({
      store: countedStore,
      roots: null,
      searchRoots: searchRoot,
      verifyEvents: async (batch) => batch.map(() => true),
    });

    getCount = 0;
    const first = await reader.query([{ search: 'hashtree', limit: 5 }]);
    const firstGets = getCount;
    expect(first.events.map((e) => e.event.id)).toEqual([note.id]);

    getCount = 0;
    const second = await reader.query([{ search: 'hashtree', limit: 5 }]);
    const secondGets = getCount;
    expect(second.events.map((e) => e.event.id)).toEqual([note.id]);
    expect(secondGets).toBeLessThan(firstGets);
  });
});
