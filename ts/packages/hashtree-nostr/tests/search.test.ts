import { describe, expect, it } from 'vitest';
import { finalizeEvent, generateSecretKey, getPublicKey } from 'nostr-tools/pure';
import { MemoryStore, nhashEncode, sha256 } from '@hashtree/core';
import {
  buildPostSearchV5RoutedBaseRun,
  compactPostSearchV5RoutedRuns,
} from '@hashtree/index';
import {
  HashtreeNostrSnapshotReader,
  HttpBlockStore,
  NostrEventStore,
  POST_SEARCH_ENRICHED_BUILD_OPTIONS,
  POST_SEARCH_VISIBLE_PROJECTION,
  PostSearchV5RoutedFederation,
  PostSearchV5RoutedSearch,
  backfillAuthorEvents,
  createEnrichedPostSearchDocument,
  createPostSearchExecution,
  createPostSearchV5VisibilityOverlay,
  openPostSearchV5RoutedCatalog,
  updatePostSearchV5VisibilityOverlay,
  writePostSearchV5RoutedCatalog,
  writePostSearchV5VisibilityOverlay,
  type StoredNostrEvent,
} from '../src/index.js';

function signNote(
  sk: Uint8Array,
  content: string,
  created_at: number,
  tags: string[][] = [],
  kind = 1,
): StoredNostrEvent {
  return finalizeEvent({ kind, created_at, tags, content }, sk) as StoredNostrEvent;
}

describe('Nostr routed event search in @hashtree/nostr', () => {
  it('indexes NostrEventStore snapshots, compacts runs, searches with enrichment, and hides deleted events via overlay', async () => {
    const store = new MemoryStore();
    const skAlice = generateSecretKey();
    const skBob = generateSecretKey();
    const publisherPubkey = getPublicKey(skAlice);

    const profileAlice = signNote(skAlice, JSON.stringify({ name: 'alice' }), 1_700_000_005, [], 0);
    const note1 = signNote(skAlice, 'Decentralized hashtree indexing is blazing fast!', 1_700_000_010, [['t', 'hashtree']]);
    const note2 = signNote(skBob, 'Building Nostr search catalogs without servers', 1_700_000_020, [['t', 'nostr']]);
    const note3 = signNote(skAlice, 'Temporary note about hashtree to delete later', 1_700_000_030, [['t', 'hashtree']]);
    const del3 = signNote(skAlice, '', 1_700_000_040, [['e', note3.id]], 5);

    const eventStore = new NostrEventStore(store);
    const snapshotRoot = (await eventStore.build(null, [profileAlice, note1, note2, note3, del3]))!;

    // Read events back via HashtreeNostrSnapshotReader
    const reader = new HashtreeNostrSnapshotReader(store);
    await reader.validateSnapshot(snapshotRoot);
    const streamed: StoredNostrEvent[] = [];
    for await (const ev of reader.streamKind(snapshotRoot, 1)) {
      streamed.push(ev);
    }
    expect(streamed.map((e) => e.id).sort()).toEqual([note1.id, note2.id, note3.id].sort());

    // Build two enriched base runs and compact them via @hashtree/index
    const runA = await buildPostSearchV5RoutedBaseRun(
      store,
      [createEnrichedPostSearchDocument(note1, ['alice']), createEnrichedPostSearchDocument(note3, ['alice'])],
      { fields: POST_SEARCH_ENRICHED_BUILD_OPTIONS.fields },
    );
    const runB = await buildPostSearchV5RoutedBaseRun(
      store,
      [createEnrichedPostSearchDocument(note2, ['bob'])],
      { fields: POST_SEARCH_ENRICHED_BUILD_OPTIONS.fields },
    );
    const merged = await compactPostSearchV5RoutedRuns(store, runA.root, runB.root, {
      skipDeepVerify: true,
    });

    // Build visibility overlay hiding note3 via kind-5 deletion
    const overlayState = updatePostSearchV5VisibilityOverlay(
      createPostSearchV5VisibilityOverlay(),
      [del3],
    ).overlay;
    const writtenOverlay = await writePostSearchV5VisibilityOverlay(store, overlayState);

    // Write routed catalog manifest & verify lookup
    const m = merged.manifest;
    const catalog = await writePostSearchV5RoutedCatalog(store, {
      publisherId: publisherPubkey,
      generatedAt: 1_700_000_050,
      batchSize: 2,
      source: {
        eventRoot: nhashEncode({ hash: snapshotRoot.hash }),
        projection: POST_SEARCH_VISIBLE_PROJECTION,
        coverage: {
          eventCount: m.documentCount,
          kinds: [1],
          since: 1_700_000_010,
          until: 1_700_000_030,
        },
      },
      runs: [{
        root: merged.root,
        level: 1,
        oldestBatch: 0,
        newestBatchExclusive: 2,
        documentCount: m.documentCount,
        postingCount: m.postingCount,
        postingPartCount: m.postingPartCount,
        termCount: m.termCount,
        storedValueCount: m.storedValueCount,
        tokenOccurrenceCount: m.tokenOccurrenceCount,
        pageCount: m.branches.documents.pageCount
          + (m.branches.postings?.pageCount ?? 0)
          + (m.branches.terms?.pageCount ?? 0),
        reachableNodeCount: m.reachableNodeCount,
        kinds: [1],
        since: 1_700_000_010,
        until: 1_700_000_030,
      }],
      overlay: {
        root: writtenOverlay.root,
        exactTombstoneCount: writtenOverlay.exactTombstoneCount,
        coordinateStateCount: writtenOverlay.coordinateStateCount,
        addressWinnerCount: writtenOverlay.addressWinnerCount,
        addressDeletionCount: writtenOverlay.addressDeletionCount,
        pageCount: writtenOverlay.pageCount,
        reachableNodeCount: writtenOverlay.reachableNodeCount,
      },
    });

    const opened = await openPostSearchV5RoutedCatalog(store, catalog.root);
    const execution = createPostSearchExecution();
    const searcher = new PostSearchV5RoutedSearch(store, execution);

    // Deleted note3 must be filtered out while note1 matches both exact & stem queries
    const hashtreeHits = await searcher.search(opened, 'hashtree');
    expect(hashtreeHits.results.map((r) => r.event.id)).toEqual([note1.id]);

    // Author name enrichment matches Bob
    const bobHits = await searcher.search(opened, 'bob');
    expect(bobHits.results.map((r) => r.event.id)).toEqual([note2.id]);

    // Federation query verifies publisher identity & returns hits (topic enrichment ranks note2 #1 for 'nostr')
    const federation = new PostSearchV5RoutedFederation(store, execution);
    const fedResponse = await federation.searchPublisher(publisherPubkey, catalog.root, 'catalogs', {
      signal: null,
      limit: 10,
      operator: 'or',
      sort: 'relevance',
      authors: null,
      kinds: null,
      since: null,
      until: null,
      requestTimeoutMs: 5_000,
    });
    expect(fedResponse.hits.map((h) => h.event.id)).toEqual([note2.id]);

    // Backfill one author prioritizing kind-1 and skipping protocol noise
    const admitted: string[] = [];
    const outcome = await backfillAuthorEvents({
      snapshotReader: reader,
      snapshotRoot,
      pubkey: getPublicKey(skAlice),
      distance: 1,
      shouldSkipEventId: () => false,
      getAuthorCounts: () => ({ total: admitted.length, other: 0 }),
      admitEvent: async (ev) => {
        admitted.push(ev.id);
        return true;
      },
      shouldInterrupt: () => false,
    });
    expect(outcome.added).toBe(2);
    expect(admitted.sort()).toEqual([note1.id, note3.id].sort());
  });

  it('HttpBlockStore batches HTBBV1 uploads and decodes presence bitsets without Node builtins', async () => {
    const first = new TextEncoder().encode('block-alpha');
    const second = new TextEncoder().encode('block-beta-123');
    const missing = new TextEncoder().encode('block-absent');
    const firstHash = await sha256(first);
    const secondHash = await sha256(second);
    const missingHash = await sha256(missing);
    const stored = new Map<string, Uint8Array>();

    const store = new HttpBlockStore('http://127.0.0.1:8080', {
      credentials: { username: 'u', password: 'p' },
      fetch: (async (input: string | URL | Request, init?: RequestInit) => {
        const req = new Request(input, init);
        const path = new URL(req.url).pathname;
        if (req.method === 'POST' && path === '/__iris/store/batch') {
          const bytes = new Uint8Array(await req.arrayBuffer());
          const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
          expect(new TextDecoder().decode(bytes.subarray(0, 8))).toBe('HTBBV1\0\0');
          const count = view.getUint32(8, false);
          let offset = 12;
          let inserted = 0;
          let insertedBytes = 0;
          for (let i = 0; i < count; i += 1) {
            const hex = Array.from(bytes.subarray(offset, offset + 32))
              .map((b) => b.toString(16).padStart(2, '0'))
              .join('');
            offset += 32;
            const ctLen = view.getUint16(offset, false);
            offset += 2;
            const dataLen = Number(view.getBigUint64(offset, false));
            offset += 8 + ctLen;
            const payload = bytes.slice(offset, offset + dataLen);
            offset += dataLen;
            if (!stored.has(hex)) {
              stored.set(hex, payload);
              inserted += 1;
              insertedBytes += payload.length;
            }
          }
          expect(offset).toBe(bytes.length);
          return Response.json({ stored: count, inserted, bytes: insertedBytes });
        }
        if (req.method === 'POST' && path === '/__iris/store/check') {
          const { hashes } = await req.json() as { hashes: string[] };
          const bitset = new Uint8Array(Math.ceil(hashes.length / 8));
          hashes.forEach((h, idx) => {
            if (stored.has(h)) {bitset[idx >> 3] = (bitset[idx >> 3] ?? 0) | (1 << (idx & 7));}
          });
          let bin = '';
          for (const b of bitset) {bin += String.fromCharCode(b);}
          return Response.json({ count: hashes.length, present: btoa(bin) });
        }
        return new Response(null, { status: 404 });
      }) as typeof fetch,
    });

    await expect(store.putBatch([
      { hash: firstHash, data: first },
      { hash: secondHash, data: second },
    ])).resolves.toEqual({ stored: 2, inserted: 2, bytes: first.length + second.length });
    await expect(store.checkMany([firstHash, missingHash, secondHash]))
      .resolves.toEqual([true, false, true]);
  });
});
