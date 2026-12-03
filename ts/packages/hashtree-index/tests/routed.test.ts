import { describe, expect, it } from 'vitest';
import { MemoryStore, nhashEncode, type Hash } from '@hashtree/core';
import {
  appendPostSearchV5BatchRun,
  buildPostSearchV5RoutedBaseRun,
  compactPostSearchV5RoutedRuns,
  completePostSearchV5Compaction,
  createPostSearchV5LeveledRunState,
  createPostSearchV5PageRouterWriter,
  decodePostSearchV5PackedPage,
  encodePostSearchV5PackedPage,
  openPostSearchV5PageRouter,
  planPostSearchV5Publication,
  readPostSearchV5PageRouter,
  readPostSearchV5RoutedRun,
  type RankedSearchDocument,
} from '../src/index.js';

function doc(id: string, content: string, title = '', hashtags: string[] = []): RankedSearchDocument {
  return {
    id,
    fields: { author: 'alice', content, title, hashtags },
    value: JSON.stringify({ id, content }),
  };
}

describe('routed leveled full-text search index', () => {
  it('round-trips canonical packed pages and page routers', async () => {
    const encoded = encodePostSearchV5PackedPage('documents', [
      ['b', '{"lengths":{"content":2}}'],
      ['a', '{"lengths":{"content":1}}'],
    ]);
    const decoded = decodePostSearchV5PackedPage(encoded);
    expect(decoded.kind).toBe('documents');
    expect(decoded.entries.map(([k]) => k)).toEqual(['a', 'b']);

    const store = new MemoryStore();
    const writer = createPostSearchV5PageRouterWriter(store, 'documents');
    await writer.appendPage(encoded);
    const summary = await writer.finish();
    const verified = await readPostSearchV5PageRouter(store, summary.root, summary);
    expect(verified.pageCount).toBe(1);
    const opened = await openPostSearchV5PageRouter(store, summary.root, summary);
    const hit = await opened.lookupPage('a');
    expect(hit?.page.entries.map(([k]) => k)).toEqual(['a', 'b']);
  });

  it('builds base runs, compacts strictly and with skipDeepVerify to identical CIDs, and enforces leveled run plans', async () => {
    class GetCountingStore extends MemoryStore {
      gets = 0;
      override async get(hash: Hash): Promise<Uint8Array | null> {
        this.gets += 1;
        return await super.get(hash);
      }
    }

    const store = new GetCountingStore();
    const leftDocs = [
      doc('doc-01', 'decentralized hashtree search engine', 'Hashtree', ['#nostr']),
      doc('doc-03', 'merkle btree storage blocks', 'Merkle', ['#bitcoin']),
    ];
    const rightDocs = [
      doc('doc-02', 'nostr search relay indexing', 'Nostr Search', ['#nostr']),
      doc('doc-04', 'hashtree compaction leveled runs', 'Compaction', ['#hashtree']),
    ];

    const left = await buildPostSearchV5RoutedBaseRun(store, leftDocs, { maxDocuments: 2 });
    const right = await buildPostSearchV5RoutedBaseRun(store, rightDocs, { maxDocuments: 2 });
    const direct = await buildPostSearchV5RoutedBaseRun(
      store,
      [...leftDocs, ...rightDocs],
      { maxDocuments: 4 },
    );

    store.gets = 0;
    const strictMerged = await compactPostSearchV5RoutedRuns(store, left.root, right.root);
    const strictGets = store.gets;

    store.gets = 0;
    const fastMerged = await compactPostSearchV5RoutedRuns(store, left.root, right.root, {
      skipDeepVerify: true,
    });
    const fastGets = store.gets;

    expect(nhashEncode(strictMerged.root)).toBe(nhashEncode(direct.root));
    expect(nhashEncode(fastMerged.root)).toBe(nhashEncode(strictMerged.root));
    expect(fastMerged.manifest).toEqual(strictMerged.manifest);
    expect(fastGets).toBeLessThan(strictGets);

    // Full structural verifier succeeds on the compacted output
    const verified = await readPostSearchV5RoutedRun(store, fastMerged.root);
    expect(verified.manifest.documentCount).toBe(4);
    expect((await verified.getTerm('hashtree'))?.documentFrequency).toBe(2);
    expect((await verified.getTerm('#nostr'))?.documentFrequency).toBe(2);

    // Leveled run carry-chain transitions cleanly
    let state = createPostSearchV5LeveledRunState(2);
    state = appendPostSearchV5BatchRun(state, {
      batch: 0,
      root: nhashEncode(left.root),
      documentCount: 2,
    });
    state = appendPostSearchV5BatchRun(state, {
      batch: 1,
      root: nhashEncode(right.root),
      documentCount: 2,
    });
    const plan = planPostSearchV5Publication(state);
    expect(plan.runnableTasks.length).toBe(1);
    const completed = completePostSearchV5Compaction(state, {
      task: plan.runnableTasks[0]!,
      outputRoot: nhashEncode(fastMerged.root),
    });
    expect(completed.state.runs.length).toBe(1);
    expect(completed.state.runs[0]!.level).toBe(1);
    expect(completed.state.runs[0]!.documentCount).toBe(4);
  });

  it('rejects duplicate documents during compaction and honors capacity limits before writing', async () => {
    const store = new MemoryStore();
    const a = await buildPostSearchV5RoutedBaseRun(store, [doc('dup-1', 'hello world')]);
    const b = await buildPostSearchV5RoutedBaseRun(store, [doc('dup-1', 'hello world')]);

    await expect(compactPostSearchV5RoutedRuns(store, a.root, b.root))
      .rejects.toThrow(/duplicate document/i);

    const c = await buildPostSearchV5RoutedBaseRun(store, [doc('unique-2', 'second doc')]);
    await expect(compactPostSearchV5RoutedRuns(store, a.root, c.root, { maxDocumentCount: 1 }))
      .rejects.toThrow(/document count exceeds capacity/i);
  });

  it('propagates optional createdAt on postings through base runs, compaction, and mixed legacy runs', async () => {
    const store = new MemoryStore();
    const legacyDoc = doc('doc-legacy', 'trump debate analysis');
    const stampedDoc: RankedSearchDocument = {
      ...doc('doc-stamped', 'trump latest news'),
      createdAt: 1_796_240_000,
    };

    const legacyRun = await buildPostSearchV5RoutedBaseRun(store, [legacyDoc]);
    const stampedRun = await buildPostSearchV5RoutedBaseRun(store, [stampedDoc]);
    const direct = await buildPostSearchV5RoutedBaseRun(store, [legacyDoc, stampedDoc]);
    const merged = await compactPostSearchV5RoutedRuns(store, legacyRun.root, stampedRun.root);

    expect(nhashEncode(merged.root)).toBe(nhashEncode(direct.root));
    const verified = await readPostSearchV5RoutedRun(store, merged.root);
    const postings = [];
    for await (const posting of verified.streamPostings('trump')) {
      postings.push(posting);
    }
    expect(postings.map((p) => ({ id: p.id, createdAt: p.createdAt }))).toEqual([
      { id: 'doc-legacy', createdAt: undefined },
      { id: 'doc-stamped', createdAt: 1_796_240_000 },
    ]);
  });
});
