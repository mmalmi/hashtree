import { readFileSync } from 'node:fs';
import { describe, it, expect, beforeEach, vi } from 'vitest';
import { BTree, escapeKey, unescapeKey } from '../src/btree.js';
import { MemoryStore, HashTree, LinkType, fromHex, toHex, type CID, type Store } from '@hashtree/core';

function sequenceRandom(sequence: number[]): () => number {
  let index = 0;
  return () => sequence[index++ % sequence.length] ?? 0;
}

describe('BTree', () => {
  let store: MemoryStore;
  let btree: BTree;
  let tree: HashTree;

  beforeEach(() => {
    store = new MemoryStore();
    btree = new BTree(store, { order: 4 }); // Small order for testing splits
    tree = new HashTree({ store });
  });

  describe('basic operations', () => {
    it('should insert and get a single key', async () => {
      const root = await btree.insert(null, 'hello', 'world');
      expect(root).not.toBeNull();
      expect(root.hash).toBeInstanceOf(Uint8Array);

      const value = await btree.get(root, 'hello');
      expect(value).toBe('world');
    });

    it('should return null for non-existent key', async () => {
      const root = await btree.insert(null, 'hello', 'world');
      const value = await btree.get(root, 'notfound');
      expect(value).toBeNull();
    });

    it('should update existing key', async () => {
      let root = await btree.insert(null, 'key', 'value1');
      root = await btree.insert(root, 'key', 'value2');

      const value = await btree.get(root, 'key');
      expect(value).toBe('value2');
    });

    it('should mutate a string leaf with one node read and two writes', async () => {
      let root = await btree.insert(null, 'a', '1');
      const get = vi.spyOn(store, 'get');
      const put = vi.spyOn(store, 'put');

      root = await btree.insert(root, 'b', '2');
      expect(get).toHaveBeenCalledTimes(1);
      expect(put).toHaveBeenCalledTimes(2);

      get.mockClear();
      put.mockClear();
      const unchanged = await btree.insert(root, 'b', '2');
      expect(unchanged).toBe(root);
      expect(get).toHaveBeenCalledTimes(2);
      expect(put).not.toHaveBeenCalled();
    });

    it('should handle multiple keys', async () => {
      let root = await btree.insert(null, 'b', '2');
      root = await btree.insert(root, 'a', '1');
      root = await btree.insert(root, 'c', '3');

      expect(await btree.get(root, 'a')).toBe('1');
      expect(await btree.get(root, 'b')).toBe('2');
      expect(await btree.get(root, 'c')).toBe('3');
    });

    it('should delete a key', async () => {
      let root = await btree.insert(null, 'a', '1');
      root = await btree.insert(root, 'b', '2');
      root = await btree.insert(root, 'c', '3');

      root = (await btree.delete(root, 'b'))!;
      expect(await btree.get(root, 'a')).toBe('1');
      expect(await btree.get(root, 'b')).toBeNull();
      expect(await btree.get(root, 'c')).toBe('3');
    });

    it('should return same root when deleting non-existent key', async () => {
      const root = await btree.insert(null, 'a', '1');
      const rootAfterDelete = await btree.delete(root, 'nonexistent');
      expect(rootAfterDelete?.hash).toEqual(root.hash);
    });

    it('should build a tree from unsorted entries', async () => {
      const root = await btree.build([
        ['d', '4'],
        ['b', '2'],
        ['a', '1'],
        ['c', '3'],
      ]);

      expect(root).not.toBeNull();
      expect(await btree.get(root, 'a')).toBe('1');
      expect(await btree.get(root, 'b')).toBe('2');
      expect(await btree.get(root, 'c')).toBe('3');
      expect(await btree.get(root, 'd')).toBe('4');
    });

    it('should keep the last value when build sees duplicate keys', async () => {
      const root = await btree.build([
        ['dup', '1'],
        ['a', 'x'],
        ['dup', '2'],
      ]);

      expect(root).not.toBeNull();
      expect(await btree.get(root, 'dup')).toBe('2');
      expect(await btree.get(root, 'a')).toBe('x');
    });

    it('should bulk-build sorted async entries without buffering the full input', async () => {
      const put = vi.spyOn(store, 'put');
      let wroteBeforeInputCompleted = false;
      async function* sortedEntries(): AsyncGenerator<[string, string]> {
        for (let index = 0; index < 200; index += 1) {
          if (index < 199 && put.mock.calls.length > 0) {
            wroteBeforeInputCompleted = true;
          }
          yield [index.toString().padStart(4, '0'), `value-${index}`];
        }
      }

      const root = await btree.buildSortedAsync(sortedEntries());
      const reference = await new BTree(new MemoryStore(), { order: 4 }).build(
        Array.from({ length: 200 }, (_, index): [string, string] => [
          index.toString().padStart(4, '0'),
          `value-${index}`,
        ]),
      );

      expect(root).not.toBeNull();
      expect(root?.hash).toEqual(reference?.hash);
      expect(wroteBeforeInputCompleted).toBe(true);
      expect(await btree.get(root, '0000')).toBe('value-0');
      expect(await btree.get(root, '0199')).toBe('value-199');
    });

    it('should reject duplicate or descending sorted async entries', async () => {
      await expect(btree.buildSortedAsync(async function* () {
        yield ['a', '1'] as [string, string];
        yield ['a', '2'] as [string, string];
      }())).rejects.toThrow('strictly increasing');

      await expect(btree.buildSortedAsync(async function* () {
        yield ['b', '2'] as [string, string];
        yield ['a', '1'] as [string, string];
      }())).rejects.toThrow('strictly increasing');
    });
  });

  describe('node splitting', () => {
    it('should split nodes when they exceed order', async () => {
      // With order 4, max keys = 3, so 4th insert triggers split
      let root = await btree.insert(null, 'd', '4');
      root = await btree.insert(root, 'b', '2');
      root = await btree.insert(root, 'f', '6');
      root = await btree.insert(root, 'a', '1');
      root = await btree.insert(root, 'c', '3');
      root = await btree.insert(root, 'e', '5');
      root = await btree.insert(root, 'g', '7');

      // All keys should still be retrievable after splits
      expect(await btree.get(root, 'a')).toBe('1');
      expect(await btree.get(root, 'b')).toBe('2');
      expect(await btree.get(root, 'c')).toBe('3');
      expect(await btree.get(root, 'd')).toBe('4');
      expect(await btree.get(root, 'e')).toBe('5');
      expect(await btree.get(root, 'f')).toBe('6');
      expect(await btree.get(root, 'g')).toBe('7');
    });

    it('should handle many insertions', async () => {
      let root: CID | null = null;
      const count = 100;

      for (let i = 0; i < count; i++) {
        const key = i.toString().padStart(5, '0');
        root = await btree.insert(root, key, `value${i}`);
      }

      // Verify all keys exist
      for (let i = 0; i < count; i++) {
        const key = i.toString().padStart(5, '0');
        expect(await btree.get(root, key)).toBe(`value${i}`);
      }
    });
  });

  describe('range queries', () => {
    it('should iterate all keys in order', async () => {
      let root = await btree.insert(null, 'c', '3');
      root = await btree.insert(root, 'a', '1');
      root = await btree.insert(root, 'b', '2');
      root = await btree.insert(root, 'd', '4');

      const entries: Array<[string, string]> = [];
      for await (const [k, v] of btree.entries(root)) {
        entries.push([k, v]);
      }

      expect(entries).toEqual([
        ['a', '1'],
        ['b', '2'],
        ['c', '3'],
        ['d', '4'],
      ]);
    });

    it('should range query with start and end', async () => {
      let root: CID | null = null;
      for (const k of ['a', 'b', 'c', 'd', 'e', 'f']) {
        root = await btree.insert(root, k, k.toUpperCase());
      }

      const entries: Array<[string, string]> = [];
      for await (const [k, v] of btree.range(root!, 'b', 'e')) {
        entries.push([k, v]);
      }

      // Range is inclusive of start, exclusive of end
      expect(entries).toEqual([
        ['b', 'B'],
        ['c', 'C'],
        ['d', 'D'],
      ]);
    });

    it('should range query with only start (gte)', async () => {
      let root: CID | null = null;
      for (const k of ['a', 'b', 'c', 'd', 'e']) {
        root = await btree.insert(root, k, k.toUpperCase());
      }

      const entries: Array<[string, string]> = [];
      for await (const [k, v] of btree.range(root!, 'c')) {
        entries.push([k, v]);
      }

      expect(entries).toEqual([
        ['c', 'C'],
        ['d', 'D'],
        ['e', 'E'],
      ]);
    });

    it('should range query with prefix', async () => {
      let root: CID | null = null;
      const keys = ['user:001', 'user:002', 'user:003', 'other:001', 'user:004'];
      for (const k of keys) {
        root = await btree.insert(root, k, k);
      }

      const entries: Array<[string, string]> = [];
      for await (const [k, v] of btree.prefix(root!, 'user:')) {
        entries.push([k, v]);
      }

      expect(entries).toEqual([
        ['user:001', 'user:001'],
        ['user:002', 'user:002'],
        ['user:003', 'user:003'],
        ['user:004', 'user:004'],
      ]);
    });
  });

  describe('link bulk build', () => {
    it('should abort CID link lookups for unavailable roots', async () => {
      const controller = new AbortController();
      const root = {
        hash: new Uint8Array(32).fill(9),
      };
      setTimeout(() => controller.abort(new Error('lookup budget exhausted')), 5);

      await expect(btree.getLink(root, 'missing', { signal: controller.signal }))
        .rejects
        .toThrow('lookup budget exhausted');
    });

    it('should mutate or reuse a leaf with one read and at most one write', async () => {
      const first = await tree.putFile(new TextEncoder().encode('first'));
      const second = await tree.putFile(new TextEncoder().encode('second'));
      let root = await btree.insertLink(null, 'a', first.cid);
      const get = vi.spyOn(store, 'get');
      const put = vi.spyOn(store, 'put');

      root = await btree.insertLink(root, 'b', second.cid);
      expect(get).toHaveBeenCalledTimes(1);
      expect(put).toHaveBeenCalledTimes(1);

      get.mockClear();
      put.mockClear();
      const unchanged = await btree.insertLink(root, 'b', second.cid);
      expect(unchanged).toBe(root);
      expect(get).toHaveBeenCalledTimes(1);
      expect(put).not.toHaveBeenCalled();
    });

    it('should build a link tree from unsorted entries', async () => {
      const a = await tree.putFile(new TextEncoder().encode('a'));
      const b = await tree.putFile(new TextEncoder().encode('b'));
      const c = await tree.putFile(new TextEncoder().encode('c'));

      const root = await btree.buildLinks([
        ['c', c.cid],
        ['a', a.cid],
        ['b', b.cid],
      ]);

      expect(root).not.toBeNull();
      expect(await btree.getLink(root, 'a')).toEqual(a.cid);
      expect(await btree.getLink(root, 'b')).toEqual(b.cid);
      expect(await btree.getLink(root, 'c')).toEqual(c.cid);
    });

    it('should keep the last cid when buildLinks sees duplicate keys', async () => {
      const first = await tree.putFile(new TextEncoder().encode('first'));
      const second = await tree.putFile(new TextEncoder().encode('second'));

      const root = await btree.buildLinks([
        ['dup', first.cid],
        ['dup', second.cid],
      ]);

      expect(root).not.toBeNull();
      expect(await btree.getLink(root, 'dup')).toEqual(second.cid);
    });

    it('should keep exact and prefix lookups consistent for non-ascii bulk-built keys', async () => {
      const unicodeBtree = new BTree(store, { order: 4 });
      const keys = [
        's:avarice:id-1',
        's:bastard:id-1',
        's:berzerker:id-1',
        's:bong:id-1',
        's:bätlick:id-1',
      ];
      const items: Array<[string, CID]> = [];

      for (const key of keys) {
        const { cid } = await tree.putFile(new TextEncoder().encode(key));
        items.push([key, cid]);
      }

      const root = await unicodeBtree.buildLinks(items);
      expect(root).not.toBeNull();

      for (const [key, cid] of items) {
        expect(await unicodeBtree.getLink(root, key)).toEqual(cid);

        const hits: string[] = [];
        for await (const [hit] of unicodeBtree.prefixLinks(root, key)) {
          hits.push(hit);
        }
        expect(hits).toEqual([key]);
      }
    });

    it('should store subtree counts on bulk-built link internal nodes', async () => {
      const entries: Array<[string, CID]> = [];
      for (let index = 0; index < 12; index += 1) {
        const key = `song-${String(index).padStart(2, '0')}`;
        const { cid } = await tree.putFile(new TextEncoder().encode(key));
        entries.push([key, cid]);
      }

      const root = await btree.buildLinks(entries);
      expect(root).not.toBeNull();
      const rootEntries = await tree.listDirectory(root!);

      expect(rootEntries.every((entry) => entry.type === LinkType.Dir && entry.size > 0)).toBe(true);
      expect(rootEntries.reduce((sum, entry) => sum + entry.size, 0)).toBe(entries.length);
      expect(await btree.countStoredLinks(root)).toBe(entries.length);
      expect(await btree.countReportedLinks(root)).toBe(entries.length);
      expect(await btree.countLinks(root)).toBe(entries.length);
      expect(await btree.scanLinkCount(root)).toBe(entries.length);
      expect(await btree.getLinkEntryAt(root, 11)).toEqual(['song-11', entries[11][1]]);
    });

    it('keeps stored counts separate from scan counts for legacy link roots', async () => {
      const entries: Array<[string, CID]> = [];
      for (let index = 0; index < 12; index += 1) {
        const key = `legacy-${String(index).padStart(2, '0')}`;
        const { cid } = await tree.putFile(new TextEncoder().encode(key));
        entries.push([key, cid]);
      }

      const leafA = (await tree.putDirectory(entries.slice(0, 6).map(([key, cid]) => ({
        name: key,
        cid,
        size: 0,
        type: LinkType.File,
      })))).cid;
      const leafB = (await tree.putDirectory(entries.slice(6).map(([key, cid]) => ({
        name: key,
        cid,
        size: 0,
        type: LinkType.File,
      })))).cid;
      const root = (await tree.putDirectory([
        { name: 'legacy-00', cid: leafA, size: 0, type: LinkType.Dir },
        { name: 'legacy-06', cid: leafB, size: 0, type: LinkType.Dir },
      ])).cid;

      expect(await btree.countStoredLinks(root)).toBeNull();
      expect(await btree.scanLinks(root)).toBe(entries.length);
      expect(await btree.countLinks(root)).toBe(entries.length);
    });

    it('verified link iteration rejects partial counted link roots', async () => {
      const { cid } = await tree.putFile(new TextEncoder().encode('song-00'));
      const goodLeaf = (await tree.putDirectory([
        {
          name: 'song-00',
          cid,
          size: 0,
          type: LinkType.File,
        },
      ])).cid;
      const emptyLeaf = (await tree.putDirectory([])).cid;
      const root = (await tree.putDirectory([
        { name: 'song-00', cid: goodLeaf, size: 1, type: LinkType.Dir },
        { name: 'song-01', cid: emptyLeaf, size: 1, type: LinkType.Dir },
      ])).cid;
      const entries: Array<[string, CID]> = [];

      await expect((async () => {
        for await (const entry of btree.linksEntries(root, { verifyCount: true })) {
          entries.push(entry);
        }
      })()).rejects.toThrow(/expected 1/);
      expect(entries).toEqual([['song-00', cid]]);
    });
  });

  describe('compound keys for Nostr', () => {
    it('should support events_by_pubkey_and_time pattern', async () => {
      let root: CID | null = null;

      // Insert events with compound keys: pubkey:timestamp
      const pubkey1 = 'npub1abc';
      const pubkey2 = 'npub1def';

      root = await btree.insert(root, `${pubkey1}:0000001000`, 'event1');
      root = await btree.insert(root, `${pubkey1}:0000002000`, 'event2');
      root = await btree.insert(root, `${pubkey1}:0000003000`, 'event3');
      root = await btree.insert(root, `${pubkey2}:0000001500`, 'event4');
      root = await btree.insert(root, `${pubkey2}:0000002500`, 'event5');

      // Query all events from pubkey1
      const pubkey1Events: string[] = [];
      for await (const [, v] of btree.prefix(root!, `${pubkey1}:`)) {
        pubkey1Events.push(v);
      }
      expect(pubkey1Events).toEqual(['event1', 'event2', 'event3']);

      // Query events from pubkey1 in time range [1500, 2500)
      const rangeEvents: string[] = [];
      for await (const [, v] of btree.range(root!, `${pubkey1}:0000001500`, `${pubkey1}:0000002500`)) {
        rangeEvents.push(v);
      }
      expect(rangeEvents).toEqual(['event2']);
    });

    it('should support events_by_pubkey_and_kind_and_time pattern', async () => {
      let root: CID | null = null;

      const pubkey = 'npub1abc';
      // Format: pubkey:kind:timestamp
      root = await btree.insert(root, `${pubkey}:00001:0000001000`, 'note1');
      root = await btree.insert(root, `${pubkey}:00001:0000002000`, 'note2');
      root = await btree.insert(root, `${pubkey}:00007:0000001500`, 'reaction1');
      root = await btree.insert(root, `${pubkey}:00001:0000003000`, 'note3');

      // Query all kind:1 notes from pubkey
      const notes: string[] = [];
      for await (const [, v] of btree.prefix(root!, `${pubkey}:00001:`)) {
        notes.push(v);
      }
      expect(notes).toEqual(['note1', 'note2', 'note3']);

      // Query all kind:7 reactions from pubkey
      const reactions: string[] = [];
      for await (const [, v] of btree.prefix(root!, `${pubkey}:00007:`)) {
        reactions.push(v);
      }
      expect(reactions).toEqual(['reaction1']);
    });
  });

  describe('persistence', () => {
    it('should persist to store and be loadable', async () => {
      let root = await btree.insert(null, 'key1', 'value1');
      root = await btree.insert(root, 'key2', 'value2');

      // Create new BTree instance with same store
      const btree2 = new BTree(store, { order: 4 });

      // Should be able to read from the persisted root
      expect(await btree2.get(root, 'key1')).toBe('value1');
      expect(await btree2.get(root, 'key2')).toBe('value2');
    });

    it('should produce deterministic hashes for same content', async () => {
      const store1 = new MemoryStore();
      const store2 = new MemoryStore();
      const bt1 = new BTree(store1, { order: 4 });
      const bt2 = new BTree(store2, { order: 4 });

      let root1 = await bt1.insert(null, 'a', '1');
      root1 = await bt1.insert(root1, 'b', '2');

      let root2 = await bt2.insert(null, 'a', '1');
      root2 = await bt2.insert(root2, 'b', '2');

      // Same operations should produce same root hash
      expect(root1.hash).toEqual(root2.hash);
    });
  });

  describe('browsable structure', () => {
    it('should create browsable directory structure', async () => {
      let root = await btree.insert(null, 'apple', 'fruit');
      root = await btree.insert(root, 'banana', 'fruit');

      // Root should be a directory with entries named after keys
      const entries = await tree.listDirectory(root);
      expect(entries.length).toBe(2);

      const names = entries.map(e => e.name).sort();
      expect(names).toEqual(['apple', 'banana']);

      // Values should be readable as files
      const appleEntry = entries.find(e => e.name === 'apple')!;
      const value = await tree.readFile(appleEntry.cid);
      expect(new TextDecoder().decode(value!)).toBe('fruit');
    });

    it('should create nested directories after split', async () => {
      // Insert enough to trigger splits (order 4, max 3 keys)
      let root = await btree.insert(null, 'a', '1');
      root = await btree.insert(root, 'b', '2');
      root = await btree.insert(root, 'c', '3');
      root = await btree.insert(root, 'd', '4'); // This should trigger a split

      // Root should now have child directories
      const entries = await tree.listDirectory(root);

      // After split, root contains directories (internal node)
      const hasDirs = entries.some(e => e.type === 2); // LinkType.Dir = 2
      expect(hasDirs).toBe(true);

      // Child directories are named after first key in subtree
      const names = entries.map(e => e.name).sort();
      expect(names.length).toBe(2); // Two children after split
    });

    it('should use directory names as boundaries (no maxKey needed)', async () => {
      let root = await btree.insert(null, 'a', '1');
      root = await btree.insert(root, 'b', '2');
      root = await btree.insert(root, 'c', '3');
      root = await btree.insert(root, 'd', '4');
      root = await btree.insert(root, 'e', '5');

      const entries = await tree.listDirectory(root);

      // Directories are named after first key - that IS the boundary
      // No meta.maxKey needed - next sibling's name is the upper bound
      const names = entries.map(e => e.name).sort();
      expect(names.length).toBeGreaterThanOrEqual(2);

      // Verify structure is self-describing
      for (const entry of entries) {
        expect(entry.meta?.maxKey).toBeUndefined(); // No maxKey metadata
      }
    });
  });

  describe('key escaping', () => {
    it('should handle keys with slashes', async () => {
      const root = await btree.insert(null, 'path/to/file', 'content');
      expect(await btree.get(root, 'path/to/file')).toBe('content');

      // Verify escaped name in directory
      const entries = await tree.listDirectory(root);
      expect(entries[0].name).toBe('path%2Fto%2Ffile');
    });

    it('should handle keys with percent signs', async () => {
      const root = await btree.insert(null, '100%', 'value');
      expect(await btree.get(root, '100%')).toBe('value');

      const entries = await tree.listDirectory(root);
      expect(entries[0].name).toBe('100%25');
    });

    it('should roundtrip escape/unescape', () => {
      const cases = [
        'simple',
        'with/slash',
        'with%percent',
        'mixed/path%value',
        '100%',
        'a/b/c',
      ];

      for (const input of cases) {
        expect(unescapeKey(escapeKey(input))).toBe(input);
      }
    });
  });

  describe('CID link operations', () => {
    it('should insert and get a CID link', async () => {
      // Create a dummy CID by storing a file
      const { cid: targetCid } = await tree.putFile(new TextEncoder().encode('video content'));

      const root = await btree.insertLink(null, 'video:001', targetCid);
      expect(root).not.toBeNull();

      const retrieved = await btree.getLink(root, 'video:001');
      expect(retrieved).not.toBeNull();
      expect(retrieved!.hash).toEqual(targetCid.hash);
    });

    it('should return null for non-existent CID link', async () => {
      const { cid: targetCid } = await tree.putFile(new TextEncoder().encode('content'));
      const root = await btree.insertLink(null, 'key', targetCid);

      const retrieved = await btree.getLink(root, 'nonexistent');
      expect(retrieved).toBeNull();
    });

    it('should return same root when inserting same CID link', async () => {
      const { cid: targetCid } = await tree.putFile(new TextEncoder().encode('content'));

      const root1 = await btree.insertLink(null, 'key', targetCid);
      const root2 = await btree.insertLink(root1, 'key', targetCid);

      // Same CID inserted -> should return same root (early exit)
      expect(root1.hash).toEqual(root2.hash);
    });

    it('should update CID link with new value', async () => {
      const { cid: cid1 } = await tree.putFile(new TextEncoder().encode('content1'));
      const { cid: cid2 } = await tree.putFile(new TextEncoder().encode('content2'));

      let root = await btree.insertLink(null, 'key', cid1);
      root = await btree.insertLink(root, 'key', cid2);

      const retrieved = await btree.getLink(root, 'key');
      expect(retrieved!.hash).toEqual(cid2.hash);
    });

    it('should handle multiple CID links', async () => {
      const { cid: cid1 } = await tree.putFile(new TextEncoder().encode('video1'));
      const { cid: cid2 } = await tree.putFile(new TextEncoder().encode('video2'));
      const { cid: cid3 } = await tree.putFile(new TextEncoder().encode('video3'));

      let root = await btree.insertLink(null, 'video:002', cid2);
      root = await btree.insertLink(root, 'video:001', cid1);
      root = await btree.insertLink(root, 'video:003', cid3);

      expect((await btree.getLink(root, 'video:001'))!.hash).toEqual(cid1.hash);
      expect((await btree.getLink(root, 'video:002'))!.hash).toEqual(cid2.hash);
      expect((await btree.getLink(root, 'video:003'))!.hash).toEqual(cid3.hash);
    });

    it('should iterate all CID links in order', async () => {
      const { cid: cid1 } = await tree.putFile(new TextEncoder().encode('c'));
      const { cid: cid2 } = await tree.putFile(new TextEncoder().encode('a'));
      const { cid: cid3 } = await tree.putFile(new TextEncoder().encode('b'));

      let root = await btree.insertLink(null, 'c', cid1);
      root = await btree.insertLink(root, 'a', cid2);
      root = await btree.insertLink(root, 'b', cid3);

      const entries: Array<[string, CID]> = [];
      for await (const entry of btree.linksEntries(root)) {
        entries.push(entry);
      }

      expect(entries.length).toBe(3);
      expect(entries[0][0]).toBe('a');
      expect(entries[1][0]).toBe('b');
      expect(entries[2][0]).toBe('c');
    });

    it('should prefix search CID links', async () => {
      const { cid: cid1 } = await tree.putFile(new TextEncoder().encode('1'));
      const { cid: cid2 } = await tree.putFile(new TextEncoder().encode('2'));
      const { cid: cid3 } = await tree.putFile(new TextEncoder().encode('3'));
      const { cid: cid4 } = await tree.putFile(new TextEncoder().encode('4'));

      let root = await btree.insertLink(null, 'video:001', cid1);
      root = await btree.insertLink(root, 'video:002', cid2);
      root = await btree.insertLink(root, 'audio:001', cid3);
      root = await btree.insertLink(root, 'video:003', cid4);

      const videoLinks: string[] = [];
      for await (const [key] of btree.prefixLinks(root, 'video:')) {
        videoLinks.push(key);
      }

      expect(videoLinks).toEqual(['video:001', 'video:002', 'video:003']);
    });

    it('should count CID links and read them by ordinal', async () => {
      const entries: Array<[string, CID]> = [];
      for (const key of ['c', 'a', 'e', 'b', 'd']) {
        const { cid } = await tree.putFile(new TextEncoder().encode(key));
        entries.push([key, cid]);
      }

      const root = await btree.buildLinks(entries);
      expect(await btree.countLinks(root)).toBe(5);
      expect(await btree.getLinkEntryAt(root, 0)).toEqual(['a', entries.find(([key]) => key === 'a')![1]]);
      expect(await btree.getLinkEntryAt(root, 3)).toEqual(['d', entries.find(([key]) => key === 'd')![1]]);
      expect(await btree.getLinkEntryAt(root, 4)).toEqual(['e', entries.find(([key]) => key === 'e')![1]]);
      expect(await btree.getLinkEntryAt(root, 5)).toBeNull();
    });

    it('should maintain subtree counts while inserting CID links', async () => {
      let root: CID | null = null;
      const entries: Array<[string, CID]> = [];
      for (let index = 0; index < 10; index += 1) {
        const key = `video:${String(index).padStart(3, '0')}`;
        const { cid } = await tree.putFile(new TextEncoder().encode(key));
        entries.push([key, cid]);
        root = await btree.insertLink(root, key, cid);
      }

      expect(root).not.toBeNull();
      const rootEntries = await tree.listDirectory(root!);
      expect(rootEntries.every((entry) => entry.type === LinkType.Dir && entry.size > 0)).toBe(true);
      expect(rootEntries.reduce((sum, entry) => sum + entry.size, 0)).toBe(entries.length);
      expect(await btree.getLinkEntryAt(root, 9)).toEqual(entries[9]);
    });

    it('should sample CID links without flattening callers into a full list', async () => {
      const entries: Array<[string, CID]> = [];
      for (const key of ['a', 'b', 'c', 'd', 'e']) {
        const { cid } = await tree.putFile(new TextEncoder().encode(key));
        entries.push([key, cid]);
      }

      const root = await btree.buildLinks(entries);
      const sampled = await btree.sampleLinks(root, 3, {
        totalCount: 5,
        random: sequenceRandom([0.0, 0.45, 0.81, 0.3, 0.9]),
      });

      expect(sampled).toEqual([
        ['e', entries.find(([key]) => key === 'e')![1]],
        ['c', entries.find(([key]) => key === 'c')![1]],
        ['a', entries.find(([key]) => key === 'a')![1]],
      ]);
    });

    it('should merge CID link trees', async () => {
      const { cid: cid1 } = await tree.putFile(new TextEncoder().encode('1'));
      const { cid: cid2 } = await tree.putFile(new TextEncoder().encode('2'));
      const { cid: cid3 } = await tree.putFile(new TextEncoder().encode('3'));

      let base = await btree.insertLink(null, 'a', cid1);
      base = await btree.insertLink(base, 'b', cid2);

      let other = await btree.insertLink(null, 'b', cid3); // duplicate key with different value
      other = await btree.insertLink(other, 'c', cid3);

      // Default: keep base value for duplicates
      const merged = await btree.mergeLinks(base, other, false);

      expect((await btree.getLink(merged, 'a'))!.hash).toEqual(cid1.hash);
      expect((await btree.getLink(merged, 'b'))!.hash).toEqual(cid2.hash); // keeps base
      expect((await btree.getLink(merged, 'c'))!.hash).toEqual(cid3.hash);
    });

    it('should merge with preferOther=true to overwrite duplicates', async () => {
      const { cid: cid1 } = await tree.putFile(new TextEncoder().encode('base'));
      const { cid: cid2 } = await tree.putFile(new TextEncoder().encode('other'));

      const base = await btree.insertLink(null, 'key', cid1);
      const other = await btree.insertLink(null, 'key', cid2);

      const merged = await btree.mergeLinks(base, other, true);

      expect((await btree.getLink(merged, 'key'))!.hash).toEqual(cid2.hash); // prefers other
    });

    it('should handle CID with encryption key', async () => {
      // Create a CID with an encryption key
      const data = new TextEncoder().encode('encrypted content');
      const { cid: cidWithKey } = await tree.putFile(data);

      const root = await btree.insertLink(null, 'encrypted', cidWithKey);
      const retrieved = await btree.getLink(root, 'encrypted');

      expect(retrieved).not.toBeNull();
      expect(retrieved!.hash).toEqual(cidWithKey.hash);
      expect(retrieved!.key).toEqual(cidWithKey.key);
    });

    it('should detect CID equality including encryption key', async () => {
      const hash = new Uint8Array(32).fill(1);
      const key1 = new Uint8Array(32).fill(2);
      const key2 = new Uint8Array(32).fill(3);

      const cid1: CID = { hash };
      const cid2: CID = { hash, key: key1 };
      const cid3: CID = { hash, key: key2 };

      // Store the hash in the store for the BTree to work
      await store.put(hash, new TextEncoder().encode('dummy'));

      const root1 = await btree.insertLink(null, 'key', cid1);
      const root2 = await btree.insertLink(null, 'key', cid2);

      // Same hash without key -> same root
      const root1b = await btree.insertLink(root1, 'key', cid1);
      expect(root1b.hash).toEqual(root1.hash);

      // Same hash with same key -> same root
      const root2b = await btree.insertLink(root2, 'key', cid2);
      expect(root2b.hash).toEqual(root2.hash);

      // Same hash with different key -> different root
      const root2c = await btree.insertLink(root2, 'key', cid3);
      expect(root2c.hash).not.toEqual(root2.hash);
    });

    it('should split nodes with CID links when exceeding order', async () => {
      // With order 4, max keys = 3, so 4th insert triggers split
      const cids: CID[] = [];
      for (let i = 0; i < 7; i++) {
        const { cid } = await tree.putFile(new TextEncoder().encode(`content${i}`));
        cids.push(cid);
      }

      let root = await btree.insertLink(null, 'd', cids[3]);
      root = await btree.insertLink(root, 'b', cids[1]);
      root = await btree.insertLink(root, 'f', cids[5]);
      root = await btree.insertLink(root, 'a', cids[0]);
      root = await btree.insertLink(root, 'c', cids[2]);
      root = await btree.insertLink(root, 'e', cids[4]);
      root = await btree.insertLink(root, 'g', cids[6]);

      // All links should still be retrievable after splits
      expect((await btree.getLink(root, 'a'))!.hash).toEqual(cids[0].hash);
      expect((await btree.getLink(root, 'b'))!.hash).toEqual(cids[1].hash);
      expect((await btree.getLink(root, 'c'))!.hash).toEqual(cids[2].hash);
      expect((await btree.getLink(root, 'd'))!.hash).toEqual(cids[3].hash);
      expect((await btree.getLink(root, 'e'))!.hash).toEqual(cids[4].hash);
      expect((await btree.getLink(root, 'f'))!.hash).toEqual(cids[5].hash);
      expect((await btree.getLink(root, 'g'))!.hash).toEqual(cids[6].hash);
    });

    it('should handle many CID link insertions', async () => {
      let root: CID | null = null;
      const count = 50;
      const cids: Map<string, CID> = new Map();

      for (let i = 0; i < count; i++) {
        const key = `key:${i.toString().padStart(5, '0')}`;
        const { cid } = await tree.putFile(new TextEncoder().encode(`value${i}`));
        cids.set(key, cid);
        root = await btree.insertLink(root, key, cid);
      }

      // Verify all links exist
      for (const [key, expectedCid] of cids) {
        const retrieved = await btree.getLink(root, key);
        expect(retrieved).not.toBeNull();
        expect(retrieved!.hash).toEqual(expectedCid.hash);
      }
    });

    it('should use LinkType.File for CID links (browsable structure)', async () => {
      const { cid: targetCid } = await tree.putFile(new TextEncoder().encode('content'));

      const root = await btree.insertLink(null, 'mylink', targetCid);

      // Root should have an entry with LinkType.File (not Blob)
      const entries = await tree.listDirectory(root);
      expect(entries.length).toBe(1);
      expect(entries[0].name).toBe('mylink');
      expect(entries[0].type).toBe(1); // LinkType.File = 1
      expect(entries[0].cid.hash).toEqual(targetCid.hash);
    });
  });

  describe('edge cases', () => {
    it('should handle empty tree', async () => {
      const entries: Array<[string, string]> = [];
      for await (const entry of btree.entries(null)) {
        entries.push(entry);
      }
      expect(entries).toEqual([]);
    });

    it('should handle single key tree', async () => {
      const root = await btree.insert(null, 'only', 'one');

      const entries: Array<[string, string]> = [];
      for await (const entry of btree.entries(root)) {
        entries.push(entry);
      }
      expect(entries).toEqual([['only', 'one']]);
    });

    it('should handle keys with special characters', async () => {
      let root = await btree.insert(null, 'key:with:colons', 'v1');
      root = await btree.insert(root, 'key/with/slashes', 'v2');
      root = await btree.insert(root, 'key with spaces', 'v3');

      expect(await btree.get(root, 'key:with:colons')).toBe('v1');
      expect(await btree.get(root, 'key/with/slashes')).toBe('v2');
      expect(await btree.get(root, 'key with spaces')).toBe('v3');
    });

    it('should handle unicode keys', async () => {
      let root = await btree.insert(null, '日本語', 'japanese');
      root = await btree.insert(root, 'émoji🎉', 'party');

      expect(await btree.get(root, '日本語')).toBe('japanese');
      expect(await btree.get(root, 'émoji🎉')).toBe('party');

      // Unicode should be preserved in directory names (not escaped)
      const entries = await tree.listDirectory(root);
      const names = entries.map(e => e.name).sort();
      expect(names).toContain('日本語');
      expect(names).toContain('émoji🎉');
    });

    it('should sort and route supplementary unicode keys in UTF-8 code-point order matching Rust', async () => {
      const smallTree = new BTree(store, { order: 4 });
      const cidA: CID = { hash: fromHex('11'.repeat(32)) };
      const cidB: CID = { hash: fromHex('22'.repeat(32)) };
      const cidC: CID = { hash: fromHex('33'.repeat(32)) };
      const cidD: CID = { hash: fromHex('44'.repeat(32)) };
      const cidE: CID = { hash: fromHex('55'.repeat(32)) };

      // Fullwidth 'ｎ' is U+FF4E (UTF-8: EF BD 8E, UTF-16: 0xFF4E).
      // Mathematical bold '𝐁' is U+1D401 (UTF-8: F0 9D 90 81, UTF-16: 0xD835 0xDC01).
      // In UTF-8 / Rust str::cmp, U+FF4E < U+1D401, whereas UTF-16 puts 0xD835 < 0xFF4E.
      const keys: Array<[string, CID]> = [
        ['t:alpha', cidA],
        ['t:ｎｏｓｔｒ', cidB],
        ['t:𝐁𝐥𝐨𝐜𝐤𝐩𝐚𝐫𝐭𝐲', cidC],
        ['tag:fips:01', cidD],
        ['tag:fips:02', cidE],
      ];

      const root = await smallTree.buildLinks(keys);
      expect(root).not.toBeNull();

      // Verify exact UTF-8 traversal order
      const traversed: string[] = [];
      for await (const [k] of smallTree.linksEntries(root)) {
        traversed.push(k);
      }
      expect(traversed).toEqual([
        't:alpha',
        't:ｎｏｓｔｒ',
        't:𝐁𝐥𝐨𝐜𝐤𝐩𝐚𝐫𝐭𝐲',
        'tag:fips:01',
        'tag:fips:02',
      ]);

      // Verify point lookups across the U+FF4E / U+1D401 split boundary
      for (const [k, expected] of keys) {
        const found = await smallTree.getLink(root, k);
        expect(found).not.toBeNull();
        expect(toHex(found!.hash)).toBe(toHex(expected.hash));
      }

      // Verify prefix lookup ending in supplementary code point
      const boldPrefix: string[] = [];
      for await (const [k] of smallTree.prefixLinks(root!, 't:𝐁')) {
        boldPrefix.push(k);
      }
      expect(boldPrefix).toEqual(['t:𝐁𝐥𝐨𝐜𝐤𝐩𝐚𝐫𝐭𝐲']);

      const fipsPrefix: string[] = [];
      for await (const [k] of smallTree.prefixLinks(root!, 'tag:fips:')) {
        fipsPrefix.push(k);
      }
      expect(fipsPrefix).toEqual(['tag:fips:01', 'tag:fips:02']);
    });

    it('should split without writing an orphaned unsplit node', async () => {
      const cids = await Promise.all(
        ['a', 'b', 'c', 'd'].map(async (k) => (await tree.putFile(new TextEncoder().encode(k))).cid),
      );
      let root = await btree.buildLinks([
        ['a', cids[0]],
        ['b', cids[1]],
        ['c', cids[2]],
      ]);
      const get = vi.spyOn(store, 'get');
      const put = vi.spyOn(store, 'put');

      root = await btree.insertLink(root, 'd', cids[3]);
      expect(get).toHaveBeenCalledTimes(1);
      // Left leaf + right leaf + new root = 3 puts (no orphaned 4-entry leaf)
      expect(put).toHaveBeenCalledTimes(3);
      expect(await btree.countStoredLinks(root)).toBe(4);
    });

    it('should delete from a multi-level tree with one read per level and no empty-node writes', async () => {
      const entries: Array<[string, CID]> = [];
      for (let i = 0; i < 20; i += 1) {
        const key = `k:${String(i).padStart(3, '0')}`;
        const { cid } = await tree.putFile(new TextEncoder().encode(key));
        entries.push([key, cid]);
      }
      const root = (await btree.buildLinks(entries))!;
      const get = vi.spyOn(store, 'get');
      const put = vi.spyOn(store, 'put');

      const afterDelete = await btree.delete(root, 'k:010');
      expect(get.mock.calls.length).toBeLessThanOrEqual(3);
      expect(put.mock.calls.length).toBeLessThanOrEqual(3);
      expect(await btree.getLink(afterDelete, 'k:010')).toBeNull();
      expect(await btree.getLink(afterDelete, 'k:011')).toEqual(entries[11][1]);

      get.mockClear();
      put.mockClear();
      const unchanged = await btree.delete(root, 'missing-key');
      expect(unchanged).toBe(root);
      expect(get.mock.calls.length).toBeLessThanOrEqual(3);
      expect(put).not.toHaveBeenCalled();
    });

    it('should batch-merge multi-level trees and preserve unknown legacy counts', async () => {
      const baseEntries: Array<[string, CID]> = [];
      const otherEntries: Array<[string, CID]> = [];
      for (let i = 0; i < 40; i += 1) {
        const { cid } = await tree.putFile(new TextEncoder().encode(`base:${i}`));
        baseEntries.push([`k:${String(i).padStart(3, '0')}`, cid]);
      }
      for (let i = 20; i < 60; i += 1) {
        const { cid } = await tree.putFile(new TextEncoder().encode(`other:${i}`));
        otherEntries.push([`k:${String(i).padStart(3, '0')}`, cid]);
      }
      const baseRoot = (await btree.buildLinks(baseEntries))!;
      const otherRoot = (await btree.buildLinks(otherEntries))!;

      // Equal root short-circuits with zero reads/writes
      const get = vi.spyOn(store, 'get');
      const put = vi.spyOn(store, 'put');
      expect(await btree.mergeLinks(baseRoot, baseRoot, true)).toBe(baseRoot);
      expect(get).not.toHaveBeenCalled();
      expect(put).not.toHaveBeenCalled();

      const mergedKeepBase = (await btree.mergeLinks(baseRoot, otherRoot, false))!;
      const mergedPreferOther = (await btree.mergeLinks(baseRoot, otherRoot, true))!;
      expect(await btree.countStoredLinks(mergedKeepBase)).toBe(60);
      expect(await btree.countStoredLinks(mergedPreferOther)).toBe(60);
      expect(await btree.getLink(mergedKeepBase, 'k:025')).toEqual(baseEntries[25][1]);
      expect(await btree.getLink(mergedPreferOther, 'k:025')).toEqual(otherEntries[5][1]);
      expect(await btree.getLink(mergedKeepBase, 'k:055')).toEqual(otherEntries[35][1]);

      // Legacy root with zero internal counts must keep countStoredLinks() === null after merge
      const leafA = (await tree.putDirectory(baseEntries.slice(0, 3).map(([name, cid]) => ({
        name,
        cid,
        size: 0,
        type: LinkType.File,
      })))).cid;
      const leafB = (await tree.putDirectory(baseEntries.slice(3, 6).map(([name, cid]) => ({
        name,
        cid,
        size: 0,
        type: LinkType.File,
      })))).cid;
      const legacyRoot = (await tree.putDirectory([
        { name: baseEntries[0][0], cid: leafA, size: 0, type: LinkType.Dir },
        { name: baseEntries[3][0], cid: leafB, size: 0, type: LinkType.Dir },
      ])).cid;
      const smallOther = (await btree.buildLinks([['k:001', otherEntries[0][1]]]))!;
      const mergedLegacy = (await btree.mergeLinks(legacyRoot, smallOther, true))!;
      expect(await btree.countStoredLinks(mergedLegacy)).toBeNull();
      expect(await btree.scanLinks(mergedLegacy)).toBe(6);
    });
  });
});

it('matches the versioned Rust B-tree root and reads published legacy blocks', async () => {
  const fixture = JSON.parse(readFileSync(new URL(
    '../../../../rust/crates/hashtree-index/tests/fixtures/link-btree.json', import.meta.url,
  ), 'utf8')) as {
    order: number;
    entries: [string, string][];
    legacy: { hash: string; key: string; blocks: Record<string, string> };
    versioned: { hash: string; key: string };
  };
  const store = new MemoryStore();
  const tree = new BTree(store, { order: fixture.order });
  let built: CID | null = null;
  for (const [key, hash] of fixture.entries) built = await tree.insertLink(built, key, { hash: fromHex(hash) });
  expect({ hash: toHex(built!.hash), key: toHex(built!.key!) }).toEqual(fixture.versioned);

  for (const [hash, block] of Object.entries(fixture.legacy.blocks)) await store.put(fromHex(hash), fromHex(block));
  const expected = [...fixture.entries].sort(([a], [b]) => a < b ? -1 : a > b ? 1 : 0);
  for (const { hash, key } of [fixture.legacy, fixture.versioned]) {
    const rows = [];
    for await (const [k, value] of tree.prefixLinks({ hash: fromHex(hash), key: fromHex(key) }, 'author')) {
      rows.push([k, toHex(value.hash)]);
    }
    expect(rows).toEqual(expected);
  }
});

it('never creates unary internal nodes and collapses pre-existing unary chains on merge', async () => {
  const store = new MemoryStore();
  const ht = new HashTree({ store });
  const btree = new BTree(store, { order: 8 });

  async function inspectShape(root: CID): Promise<{ maxDepth: number; unaryCount: number }> {
    const stack: Array<{ cid: CID; depth: number }> = [{ cid: root, depth: 1 }];
    let maxDepth = 0;
    let unaryCount = 0;
    while (stack.length > 0) {
      const { cid, depth } = stack.pop()!;
      if (depth > maxDepth) maxDepth = depth;
      const entries = await ht.listDirectory(cid);
      const isLeaf = entries.length === 0 || entries.some((entry) => entry.type !== LinkType.Dir);
      if (isLeaf) continue;
      if (entries.length === 1) unaryCount += 1;
      for (const entry of entries) stack.push({ cid: entry.cid, depth: depth + 1 });
    }
    return { maxDepth, unaryCount };
  }

  // Bulk build & streaming build where leaves % maxKeys === 1 (50 items -> 8 leaves at maxKeys=7)
  const items: Array<[string, string]> = Array.from({ length: 50 }, (_, i) => [
    `k:${String(i).padStart(4, '0')}`,
    `v:${i}`,
  ]);
  const bulkRoot = (await btree.build(items))!;
  const sortedRoot = (await btree.buildSortedAsync(items))!;
  expect(await inspectShape(bulkRoot)).toEqual(expect.objectContaining({ unaryCount: 0 }));
  expect(await inspectShape(sortedRoot)).toEqual(expect.objectContaining({ unaryCount: 0 }));
  expect(toHex(sortedRoot.hash)).toBe(toHex(bulkRoot.hash));

  // Self-healing a pre-existing 10-deep unary chain via mergeLinks
  const leafCid = (await ht.putDirectory([
    { name: 'a', cid: { hash: new Uint8Array(32).fill(1) }, size: 0, type: LinkType.File },
    { name: 'b', cid: { hash: new Uint8Array(32).fill(2) }, size: 0, type: LinkType.File },
  ])).cid;
  let chainCid = leafCid;
  for (let i = 0; i < 10; i++) {
    chainCid = (await ht.putDirectory([
      { name: 'a', cid: chainCid, size: 2, type: LinkType.Dir },
    ])).cid;
  }
  expect(await inspectShape(chainCid)).toEqual({ maxDepth: 11, unaryCount: 10 });

  const delta = (await btree.buildLinks([['c', { hash: new Uint8Array(32).fill(3) }]]))!;
  const healed = (await btree.mergeLinks(chainCid, delta, true))!;
  expect(await inspectShape(healed)).toEqual({ maxDepth: 1, unaryCount: 0 });
});

it('supports parallel in-order rangeLinks and range scans while staying narrow on leaf 0', async () => {
  const backing = new MemoryStore();
  const ht = new HashTree({ store: backing });
  const writer = new BTree(backing, { order: 4 });
  let linkRoot: CID | null = null;
  let valueRoot: CID | null = null;
  const expectedLinks: string[] = [];
  const expectedValues: Array<[string, string]> = [];
  for (let i = 0; i < 64; i += 1) {
    const key = `k:${String(i).padStart(4, '0')}`;
    const value = `v:${i}`;
    const { cid } = await ht.putFile(new TextEncoder().encode(value));
    linkRoot = await writer.insertLink(linkRoot, key, cid);
    valueRoot = await writer.insert(valueRoot, key, value);
    expectedLinks.push(key);
    expectedValues.push([key, value]);
  }

  const wrapDelayedStore = (delayMs: number) => {
    let active = 0;
    const stats = { maxConcurrent: 0, gets: 0 };
    const wrapped: Store = {
      async get(hash) {
        stats.gets += 1;
        active += 1;
        if (active > stats.maxConcurrent) stats.maxConcurrent = active;
        try {
          await new Promise((resolve) => setTimeout(resolve, delayMs));
          return await backing.get(hash);
        } finally {
          active -= 1;
        }
      },
      has: (hash) => backing.has(hash),
      put: (hash, data) => backing.put(hash, data),
      delete: (hash) => backing.delete(hash),
    };
    return { store: wrapped, stats };
  };

  // Single-key break stays narrow (concurrency = 1, zero speculative reads).
  const narrow = wrapDelayedStore(4);
  const narrowReader = new BTree(narrow.store, { order: 4 });
  const firstOnly: string[] = [];
  for await (const [k] of narrowReader.rangeLinks(linkRoot!, 'k:0010', 'k:0050', { maxParallel: 8 })) {
    firstOnly.push(k);
    break;
  }
  expect(firstOnly).toEqual(['k:0010']);
  expect(narrow.stats.maxConcurrent).toBe(1);

  // Full multi-leaf rangeLinks scan preserves exact order and overlaps reads.
  const parallel = wrapDelayedStore(4);
  const parallelReader = new BTree(parallel.store, { order: 4 });
  const rangedLinks: string[] = [];
  for await (const [k] of parallelReader.rangeLinks(linkRoot!, 'k:0005', 'k:0055', { maxParallel: 8 })) {
    rangedLinks.push(k);
  }
  expect(rangedLinks).toEqual(expectedLinks.slice(5, 55));
  expect(parallel.stats.maxConcurrent).toBeGreaterThan(1);

  // String-value range() also supports maxParallel and matches exact bounds.
  const parallelValues: Array<[string, string]> = [];
  for await (const pair of parallelReader.range(valueRoot!, 'k:0012', 'k:0030', { maxParallel: 8 })) {
    parallelValues.push(pair);
  }
  expect(parallelValues).toEqual(expectedValues.slice(12, 30));

  // Pre-aborted signal fails cleanly.
  const ac = new AbortController();
  ac.abort(new Error('cancelled'));
  await expect((async () => {
    for await (const _entry of parallelReader.rangeLinks(linkRoot!, 'k:0000', 'k:0064', {
      maxParallel: 8,
      signal: ac.signal,
    })) {
      // should abort immediately
    }
  })()).rejects.toThrow('cancelled');

  // Aborting while a Store.get is in flight wakes the scanner immediately without hanging.
  let releaseGet!: () => void;
  const blockedGet = new Promise<void>((resolve) => {
    releaseGet = resolve;
  });
  let startedGet = false;
  const blockingStore: Store = {
    async get(hash) {
      startedGet = true;
      await blockedGet;
      return await backing.get(hash);
    },
    has: (hash) => backing.has(hash),
    put: (hash, data) => backing.put(hash, data),
    delete: (hash) => backing.delete(hash),
  };
  const blockingReader = new BTree(blockingStore, { order: 4 });
  const inFlightAbort = new AbortController();
  const inFlightScan = (async () => {
    for await (const _entry of blockingReader.rangeLinks(linkRoot!, 'k:0000', 'k:0064', {
      maxParallel: 8,
      signal: inFlightAbort.signal,
    })) {
      // aborted before first leaf arrives
    }
  })();
  await new Promise((resolve) => setTimeout(resolve, 10));
  expect(startedGet).toBe(true);
  inFlightAbort.abort(new Error('in-flight cancel'));
  await expect(inFlightScan).rejects.toThrow('in-flight cancel');
  releaseGet();
});

it('merges a huge tree into a tiny tree and two forked trees without scanning shared subtrees', async () => {
  const store = new MemoryStore();
  const ht = new HashTree({ store });
  const btree = new BTree(store, { order: 4 });

  const largeEntries: Array<[string, CID]> = [];
  for (let i = 0; i < 180; i += 1) {
    const { cid } = await ht.putFile(new TextEncoder().encode(`large:${i}`));
    largeEntries.push([`k:${String(i).padStart(4, '0')}`, cid]);
  }
  const largeRoot = (await btree.buildLinks(largeEntries))!;

  const { cid: conflictBaseCid } = await ht.putFile(new TextEncoder().encode('tiny-conflict-base'));
  const { cid: tinyExtraCid } = await ht.putFile(new TextEncoder().encode('tiny-extra'));
  const tinyRoot = (await btree.buildLinks([
    ['k:0050', conflictBaseCid],
    ['k:9999', tinyExtraCid],
  ]))!;

  // Merging a 180-entry tree into a 2-entry tree auto-swaps and reads only O(small * log(large)) blocks
  const get = vi.spyOn(store, 'get');
  const mergedKeepTiny = (await btree.mergeLinks(tinyRoot, largeRoot, false))!;
  const readsKeepTiny = get.mock.calls.length;
  expect(readsKeepTiny).toBeLessThan(35);
  expect(await btree.countStoredLinks(mergedKeepTiny)).toBe(181);
  expect(await btree.getLink(mergedKeepTiny, 'k:0050')).toEqual(conflictBaseCid);
  expect(await btree.getLink(mergedKeepTiny, 'k:9999')).toEqual(tinyExtraCid);
  expect(await btree.getLink(mergedKeepTiny, 'k:0123')).toEqual(largeEntries[123][1]);

  get.mockClear();
  const mergedPreferLarge = (await btree.mergeLinks(tinyRoot, largeRoot, true))!;
  const readsPreferLarge = get.mock.calls.length;
  expect(readsPreferLarge).toBeLessThan(35);
  expect(await btree.countStoredLinks(mergedPreferLarge)).toBe(181);
  expect(await btree.getLink(mergedPreferLarge, 'k:0050')).toEqual(largeEntries[50][1]);
  expect(await btree.getLink(mergedPreferLarge, 'k:9999')).toEqual(tinyExtraCid);

  // Two forks of the same 180-entry tree that each mutate 2 keys skip all shared subtrees
  const { cid: forkACid1 } = await ht.putFile(new TextEncoder().encode('fork-a-1'));
  const { cid: forkACid2 } = await ht.putFile(new TextEncoder().encode('fork-a-2'));
  const { cid: forkBCid1 } = await ht.putFile(new TextEncoder().encode('fork-b-1'));
  const { cid: forkBCid2 } = await ht.putFile(new TextEncoder().encode('fork-b-2'));
  let forkA = await btree.insertLink(largeRoot, 'k:0005a', forkACid1);
  forkA = await btree.insertLink(forkA, 'k:0175a', forkACid2);
  let forkB = await btree.insertLink(largeRoot, 'k:0088b', forkBCid1);
  forkB = await btree.insertLink(forkB, 'k:0140', forkBCid2);

  get.mockClear();
  const mergedForks = (await btree.mergeLinks(forkA, forkB, true))!;
  const readsForks = get.mock.calls.length;
  expect(readsForks).toBeLessThan(55);
  expect(await btree.countStoredLinks(mergedForks)).toBe(183);
  expect(await btree.getLink(mergedForks, 'k:0005a')).toEqual(forkACid1);
  expect(await btree.getLink(mergedForks, 'k:0175a')).toEqual(forkACid2);
  expect(await btree.getLink(mergedForks, 'k:0088b')).toEqual(forkBCid1);
  expect(await btree.getLink(mergedForks, 'k:0140')).toEqual(forkBCid2);

  // String merge also skips shared subtrees
  const stringEntries: Array<[string, string]> = Array.from({ length: 120 }, (_, i) => [
    `s:${String(i).padStart(4, '0')}`,
    `val:${i}`,
  ]);
  const stringBase = (await btree.build(stringEntries))!;
  const stringFork = await btree.insert(stringBase, 's:0060a', 'added-in-fork');
  get.mockClear();
  const mergedStrings = (await btree.merge(stringBase, stringFork, true))!;
  expect(get.mock.calls.length).toBeLessThan(40);
  expect(await btree.get(mergedStrings, 's:0060a')).toBe('added-in-fork');
  expect(await btree.get(mergedStrings, 's:0000')).toBe('val:0');
  expect(await btree.get(mergedStrings, 's:0119')).toBe('val:119');
});

it('wave-batches getLinks with single-visit node reads and reuses decoded node LRU cache', async () => {
  const store = new MemoryStore();
  const ht = new HashTree({ store });
  const writer = new BTree(store, { order: 8 });
  const entries: Array<[string, CID]> = [];
  for (let i = 0; i < 200; i += 1) {
    const { cid } = await ht.putFile(new TextEncoder().encode(`item:${i}`));
    entries.push([`k:${String(i).padStart(4, '0')}`, cid]);
  }
  const root = (await writer.buildLinks(entries))!;

  const reader = new BTree(store, { order: 8, nodeCacheSize: 256 });
  const seenHashes = new Set<string>();
  let totalGets = 0;
  const origGet = store.get.bind(store);
  const getSpy = vi.spyOn(store, 'get').mockImplementation(async (hash) => {
    totalGets += 1;
    seenHashes.add(Buffer.from(hash).toString('hex'));
    return origGet(hash);
  });

  const keys = [
    ...Array.from({ length: 40 }, (_, i) => `k:${String(i * 5).padStart(4, '0')}`),
    'k:missing-a',
    'k:missing-z',
  ];
  const streamed = new Map<string, CID>();
  const results = await reader.getLinks(root, keys, {
    onMatch: (key, cid) => streamed.set(key, cid),
  });

  expect(results.size).toBe(40);
  expect(streamed.size).toBe(40);
  for (let i = 0; i < 40; i += 1) {
    const key = `k:${String(i * 5).padStart(4, '0')}`;
    expect(results.get(key)).toEqual(entries[i * 5]![1]);
    expect(streamed.get(key)).toEqual(entries[i * 5]![1]);
  }
  expect(results.has('k:missing-a')).toBe(false);
  expect(results.has('k:missing-z')).toBe(false);
  // Every visited B-tree node should be fetched at most once during the wave descent.
  expect(totalGets).toBe(seenHashes.size);

  // Repeat query hits the decoded node LRU cache with zero backing store reads.
  getSpy.mockClear();
  totalGets = 0;
  const cachedResults = await reader.getLinks(root, keys);
  expect(cachedResults).toEqual(results);
  expect(totalGets).toBe(0);
  getSpy.mockRestore();
});
