/**
 * Unit tests for DexieStore
 */
import { describe, it, expect, beforeEach, afterEach, vi } from 'vitest';
import Dexie from 'dexie';
import { toHex } from '@hashtree/core';
import { DexieStore } from './index.js';

// Helper to create a hash from data (simplified for tests)
function makeHash(data: Uint8Array): Uint8Array {
  // Create a 32-byte hash-like value (not cryptographic, just for testing)
  const hash = new Uint8Array(32);
  for (let i = 0; i < data.length && i < 32; i++) {
    hash[i] = data[i];
  }
  // Add some uniqueness based on length
  hash[31] = data.length % 256;
  return hash;
}

describe('DexieStore', () => {
  let store: DexieStore;
  const TEST_DB_NAME = 'test-dexie-store';

  beforeEach(async () => {
    // Delete any existing test database
    await DexieStore.deleteDatabase(TEST_DB_NAME);
    store = new DexieStore(TEST_DB_NAME);
  });

  afterEach(async () => {
    store.close();
    await DexieStore.deleteDatabase(TEST_DB_NAME);
  });

  it('backfills an existing v3 cache and preserves its most recent reads', async () => {
    const old = new Dexie(TEST_DB_NAME);
    old.version(3).stores({ blobs: '&hashHex, lastAccess', accesses: '&hashHex, lastAccess' });
    const a = makeHash(Uint8Array.of(1)), b = makeHash(Uint8Array.of(2));
    await old.table('blobs').bulkPut([
      { hashHex: toHex(a), data: new Uint8Array(10), lastAccess: 1 },
      { hashHex: toHex(b), data: new Uint8Array(20), lastAccess: 2 },
    ]);
    await old.table('accesses').put({ hashHex: toHex(a), lastAccess: 3 });
    old.close();
    expect(await store.totalBytes()).toBe(30);
    expect(await store.evict(10)).toBe(1);
    expect(await store.has(a)).toBe(true);
    expect(await store.totalBytes()).toBe(10);
  });

  it.each([1, 2])('upgrades a v%i cache that predates the access table', async (version) => {
    const old = new Dexie(TEST_DB_NAME);
    old.version(version).stores({ blobs: version === 1 ? '&hashHex' : '&hashHex, lastAccess' });
    const hash = makeHash(Uint8Array.of(1));
    await old.table('blobs').put({ hashHex: toHex(hash), data: new Uint8Array(11),
      ...(version === 2 ? { lastAccess: 2 } : {}) });
    old.close();
    expect(await store.totalBytes()).toBe(11);
    expect(await store.get(hash)).toEqual(new Uint8Array(11));
    expect(await store.evict(0)).toBe(1);
    expect(await store.totalBytes()).toBe(0);
  });

  it('shares exact accounting across writes, replacements, late touches and clears', async () => {
    const other = new DexieStore(TEST_DB_NAME);
    const a = makeHash(Uint8Array.of(1)), b = makeHash(Uint8Array.of(2));
    try {
      await Promise.all([store.put(a, new Uint8Array(10)), other.put(b, new Uint8Array(20))]);
      expect(await store.totalBytes()).toBe(30);
      await other.putMany([{hash: a, data: new Uint8Array(4)}, {hash: a, data: new Uint8Array(1)}]);
      expect(await store.totalBytes()).toBe(21);
      await store.get(b);
      expect(await other.delete(b)).toBe(true);
      // Flush this connection's earlier read after the deletion on the other connection.
      await store.put(a, new Uint8Array(7));
      expect(await store.delete(b)).toBe(false);
      expect(await other.totalBytes()).toBe(7);
      await other.clear();
      expect(await store.totalBytes()).toBe(0);
    } finally { other.close(); }
  });

  it('upgrades a v4 cache to v5, backfills O(1) count, and drops dead lastAccess indexes', async () => {
    const old = new Dexie(TEST_DB_NAME);
    old.version(4).stores({
      blobs: '&hashHex, lastAccess',
      accesses: '&hashHex, lastAccess, [lastAccess+hashHex]',
      stats: '&id',
    });
    const a = makeHash(Uint8Array.of(10)), b = makeHash(Uint8Array.of(20));
    await old.table('blobs').bulkPut([
      { hashHex: toHex(a), data: new Uint8Array(15), lastAccess: 1 },
      { hashHex: toHex(b), data: new Uint8Array(25), lastAccess: 2 },
    ]);
    await old.table('accesses').bulkPut([
      { hashHex: toHex(a), size: 15, lastAccess: 5 },
      { hashHex: toHex(b), size: 25, lastAccess: 2 },
    ]);
    await old.table('stats').put({ id: 'bytes', value: 40 });
    old.close();

    expect(await store.getStats()).toEqual({ count: 2, bytes: 40 });
    expect(await store.count()).toBe(2);
    expect(await store.totalBytes()).toBe(40);
    expect(await store.sizeOf(a)).toBe(15);

    const idb = (store as unknown as { db: Dexie }).db.backendDB();
    const tx = idb.transaction(['blobs', 'accesses'], 'readonly');
    expect(Array.from(tx.objectStore('blobs').indexNames)).toEqual([]);
    expect(Array.from(tx.objectStore('accesses').indexNames)).toEqual(['[lastAccess+hashHex]']);

    expect(await store.evict(15)).toBe(1);
    expect(await store.has(a)).toBe(true);
    expect(await store.has(b)).toBe(false);
    expect(await store.getStats()).toEqual({ count: 1, bytes: 15 });
  });

  describe('putMany', () => {
    it('stores several blobs in a single transaction', async () => {
      await store.count(); // warm DB open
      const entries = Array.from({ length: 40 }, (_, index) => {
        const data = new TextEncoder().encode(`entry ${index}`);
        return { hash: makeHash(Uint8Array.from([index, 7, ...data])), data };
      });
      const txSpy = vi.spyOn(IDBDatabase.prototype, 'transaction');

      try {
        await expect(store.putMany(entries)).resolves.toBe(true);
        const rwCalls = txSpy.mock.calls.filter(([, mode]) => mode === 'readwrite');
        expect(rwCalls).toHaveLength(1);
      } finally {
        txSpy.mockRestore();
      }
      expect(await store.count()).toBe(entries.length);
      for (const entry of entries) {
        expect(await store.get(entry.hash)).toEqual(entry.data);
      }
    });

    it('replaces existing entries and keeps the last value for a repeated hash', async () => {
      const hash = makeHash(Uint8Array.from([1, 2, 3]));
      await store.put(hash, Uint8Array.from([1]));

      await store.putMany([
        { hash, data: Uint8Array.from([2]) },
        { hash, data: Uint8Array.from([3]) },
      ]);

      expect(await store.get(hash)).toEqual(Uint8Array.from([3]));
      expect(await store.count()).toBe(1);
    });

    it('does nothing for an empty batch', async () => {
      await expect(store.putMany([])).resolves.toBe(true);
      expect(await store.count()).toBe(0);
    });

    it('makes entries visible to eviction accounting', async () => {
      await store.putMany([
        { hash: makeHash(Uint8Array.from([4])), data: new Uint8Array(100) },
        { hash: makeHash(Uint8Array.from([5])), data: new Uint8Array(50) },
      ]);

      expect(await store.totalBytes()).toBe(150);
    });
  });

  describe('put and get', () => {
    it('should store and retrieve data', async () => {
      const data = new TextEncoder().encode('hello world');
      const hash = makeHash(data);

      await store.put(hash, data);
      const retrieved = await store.get(hash);

      expect(retrieved).not.toBeNull();
      expect(new TextDecoder().decode(retrieved!)).toBe('hello world');
    });

    it('should return null for non-existent hash', async () => {
      const hash = makeHash(new Uint8Array([1, 2, 3]));
      const retrieved = await store.get(hash);
      expect(retrieved).toBeNull();
    });

    it('should handle empty data', async () => {
      const data = new Uint8Array(0);
      const hash = makeHash(data);

      await store.put(hash, data);
      const retrieved = await store.get(hash);

      expect(retrieved).not.toBeNull();
      expect(retrieved!.length).toBe(0);
    });

    it('should handle binary data', async () => {
      const data = new Uint8Array([0, 1, 127, 128, 255]);
      const hash = makeHash(data);

      await store.put(hash, data);
      const retrieved = await store.get(hash);

      expect(retrieved).not.toBeNull();
      expect(Array.from(retrieved!)).toEqual([0, 1, 127, 128, 255]);
    });
  });

  describe('has', () => {
    it('should return true for existing data', async () => {
      const data = new TextEncoder().encode('test');
      const hash = makeHash(data);

      await store.put(hash, data);
      expect(await store.has(hash)).toBe(true);
    });

    it('should return false for non-existent data', async () => {
      const hash = makeHash(new Uint8Array([1, 2, 3]));
      expect(await store.has(hash)).toBe(false);
    });
  });

  describe('delete', () => {
    it('should delete existing data', async () => {
      const data = new TextEncoder().encode('to delete');
      const hash = makeHash(data);

      await store.put(hash, data);
      expect(await store.has(hash)).toBe(true);

      const deleted = await store.delete(hash);
      expect(deleted).toBe(true);
      expect(await store.has(hash)).toBe(false);
    });

    it('should return false for non-existent data', async () => {
      const hash = makeHash(new Uint8Array([1, 2, 3]));
      const deleted = await store.delete(hash);
      expect(deleted).toBe(false);
    });
  });

  describe('count and totalBytes', () => {
    it('should count items correctly', async () => {
      expect(await store.count()).toBe(0);

      const data1 = new TextEncoder().encode('one');
      const data2 = new TextEncoder().encode('two');
      const data3 = new TextEncoder().encode('three');

      await store.put(makeHash(data1), data1);
      expect(await store.count()).toBe(1);

      await store.put(makeHash(data2), data2);
      expect(await store.count()).toBe(2);

      await store.put(makeHash(data3), data3);
      expect(await store.count()).toBe(3);
    });

    it('should calculate total bytes correctly', async () => {
      expect(await store.totalBytes()).toBe(0);

      const data1 = new Uint8Array(100);
      const data2 = new Uint8Array(200);
      data2[0] = 1; // Make it different from data1

      await store.put(makeHash(data1), data1);
      expect(await store.totalBytes()).toBe(100);

      await store.put(makeHash(data2), data2);
      expect(await store.totalBytes()).toBe(300);
    });
  });

  describe('keys', () => {
    it('should return all stored hashes', async () => {
      const data1 = new TextEncoder().encode('one');
      const data2 = new TextEncoder().encode('two');
      const hash1 = makeHash(data1);
      const hash2 = makeHash(data2);

      await store.put(hash1, data1);
      await store.put(hash2, data2);

      const keys = await store.keys();
      expect(keys.length).toBe(2);
    });

    it('should return empty array for empty store', async () => {
      const keys = await store.keys();
      expect(keys.length).toBe(0);
    });
  });

  describe('clear', () => {
    it('should remove all data', async () => {
      const data1 = new TextEncoder().encode('one');
      const data2 = new TextEncoder().encode('two');

      await store.put(makeHash(data1), data1);
      await store.put(makeHash(data2), data2);
      expect(await store.count()).toBe(2);

      await store.clear();
      expect(await store.count()).toBe(0);
    });
  });

  describe('persistence', () => {
    it('should persist data across store instances', async () => {
      const data = new TextEncoder().encode('persistent');
      const hash = makeHash(data);

      await store.put(hash, data);
      store.close();

      // Create new instance with same db name
      const store2 = new DexieStore(TEST_DB_NAME);
      const retrieved = await store2.get(hash);

      expect(retrieved).not.toBeNull();
      expect(new TextDecoder().decode(retrieved!)).toBe('persistent');

      store2.close();
    });
  });

  describe('evict', () => {
    it('should evict entries when over limit', async () => {
      // Add 3 entries of 100 bytes each (300 bytes total)
      const data1 = new Uint8Array(100);
      const data2 = new Uint8Array(100);
      const data3 = new Uint8Array(100);
      data1[0] = 1;
      data2[0] = 2;
      data3[0] = 3;

      const hash1 = makeHash(data1);
      const hash2 = makeHash(data2);
      const hash3 = makeHash(data3);

      await store.put(hash1, data1);
      // Small delay to ensure different lastAccess times
      await new Promise(r => setTimeout(r, 10));
      await store.put(hash2, data2);
      await new Promise(r => setTimeout(r, 10));
      await store.put(hash3, data3);

      expect(await store.count()).toBe(3);
      expect(await store.totalBytes()).toBe(300);

      // Evict to max 150 bytes - should remove oldest entries
      const evicted = await store.evict(150);
      expect(evicted).toBeGreaterThan(0);

      const remaining = await store.totalBytes();
      expect(remaining).toBeLessThanOrEqual(150);
    });

    it('should not evict when under limit', async () => {
      const data = new Uint8Array(100);
      const hash = makeHash(data);
      await store.put(hash, data);

      const evicted = await store.evict(1000);
      expect(evicted).toBe(0);
      expect(await store.count()).toBe(1);
    });

    it('should evict least recently used first', async () => {
      const data1 = new Uint8Array(100);
      const data2 = new Uint8Array(100);
      const data3 = new Uint8Array(100);
      data1[0] = 1;
      data2[0] = 2;
      data3[0] = 3;

      const hash1 = makeHash(data1);
      const hash2 = makeHash(data2);
      const hash3 = makeHash(data3);

      // Put in order: 1, 2, 3 with delays to ensure different lastAccess times
      await store.put(hash1, data1);
      await new Promise(r => setTimeout(r, 50));
      await store.put(hash2, data2);
      await new Promise(r => setTimeout(r, 50));
      await store.put(hash3, data3);

      // Access hash1 to make it recently used
      await new Promise(r => setTimeout(r, 50));
      await store.get(hash1);
      // Wait for the fire-and-forget lastAccess update to complete
      await new Promise(r => setTimeout(r, 100));

      // Evict to max 200 bytes - should remove hash2 (oldest after hash1 was accessed)
      await store.evict(200);

      // hash1 and hash3 should remain (most recently accessed/created)
      expect(await store.has(hash1)).toBe(true);
      expect(await store.has(hash2)).toBe(false);
      expect(await store.has(hash3)).toBe(true);
    });

    it('should honor a recent get during eviction without waiting for background lastAccess writes', async () => {
      const data1 = new Uint8Array(100);
      const data2 = new Uint8Array(100);
      const data3 = new Uint8Array(100);
      data1[0] = 1;
      data2[0] = 2;
      data3[0] = 3;

      const hash1 = makeHash(data1);
      const hash2 = makeHash(data2);
      const hash3 = makeHash(data3);

      await store.put(hash1, data1);
      await new Promise(r => setTimeout(r, 50));
      await store.put(hash2, data2);
      await new Promise(r => setTimeout(r, 50));
      await store.put(hash3, data3);

      await new Promise(r => setTimeout(r, 50));
      await store.get(hash1);

      await store.evict(200);

      expect(await store.has(hash1)).toBe(true);
      expect(await store.has(hash2)).toBe(false);
      expect(await store.has(hash3)).toBe(true);
    });

    it('counts and evicts across bounded batches while retaining protected blobs', async () => {
      const hashes: Uint8Array[] = [];
      for (let index = 0; index < 150; index++) {
        const data = new Uint8Array(100 + index);
        data[0] = index;
        const hash = makeHash(data);
        hashes.push(hash);
        await store.put(hash, data);
      }
      const protectedHashes = new Set(hashes.filter((_, index) => index % 3 === 0).map(toHex));
      const db = (store as any).db;
      const getAll = vi.spyOn(IDBObjectStore.prototype, 'getAll');
      const objGet = vi.spyOn(IDBObjectStore.prototype, 'get');
      const objDelete = vi.spyOn(IDBObjectStore.prototype, 'delete');
      const txSpy = vi.spyOn(IDBDatabase.prototype, 'transaction');
      try {
        expect(await store.totalBytes()).toBe(26175);
        expect(getAll).not.toHaveBeenCalled();
        expect(await store.evict(0, protectedHashes)).toBe(100);
        expect(objGet.mock.contexts.some(table => (table as IDBObjectStore).name === 'blobs')).toBe(false);
        expect(getAll.mock.contexts.some(table => (table as IDBObjectStore).name === 'blobs')).toBe(false);
        const rwTxns = txSpy.mock.calls.filter(([, mode]) => mode === 'readwrite');
        expect(rwTxns.length).toBeLessThan(10);
        const deletedBlobs = objDelete.mock.calls
          .filter((_, i) => (objDelete.mock.contexts[i] as IDBObjectStore).name === 'blobs')
          .map(([k]) => k);
        const deletedAccesses = objDelete.mock.calls
          .filter((_, i) => (objDelete.mock.contexts[i] as IDBObjectStore).name === 'accesses')
          .map(([k]) => k);
        expect(deletedBlobs).toEqual(deletedAccesses);
        expect(deletedBlobs).toHaveLength(100);
        expect(await db.accesses.count()).toBe(50);
        expect(await store.count()).toBe(50);
        for (const hash of hashes) expect(await store.has(hash)).toBe(protectedHashes.has(toHex(hash)));
      } finally { vi.restoreAllMocks(); }
    });

    it('serializes concurrent eviction requests without deleting beyond the target', async () => {
      for (let index = 0; index < 130; index++) {
        const data = new Uint8Array(100); data[0] = index;
        await store.put(makeHash(data), data);
      }
      const other = new DexieStore(TEST_DB_NAME);
      try {
        const removed = await Promise.all([store.evict(100), other.evict(100)]);
        expect(removed.reduce((total, count) => total + count, 0)).toBe(129);
      } finally { other.close(); }
      expect(await store.count()).toBe(1);
      expect(await store.totalBytes()).toBe(100);
    });

    it('rolls back a deletion batch if deleting access metadata fails', async () => {
      const hashes = [makeHash(new Uint8Array([1])), makeHash(new Uint8Array([2]))];
      for (const hash of hashes) await store.put(hash, new Uint8Array(100));
      const db = (store as any).db;
      const origDelete = IDBObjectStore.prototype.delete;
      const evicted: string[] = [];
      let failedOnce = false;
      const deleteSpy = vi.spyOn(IDBObjectStore.prototype, 'delete').mockImplementation(function (
        this: IDBObjectStore,
        key: IDBValidKey | IDBKeyRange,
      ) {
        if (this.name === 'accesses' && !failedOnce) {
          failedOnce = true;
          throw new Error('metadata failure');
        }
        return origDelete.call(this, key);
      });
      try {
        expect(await store.evict(0, new Set(), { onEvicted: (keys) => evicted.push(...keys) })).toBe(0);
        expect(evicted).toEqual([]);
        expect(await db.accesses.count()).toBe(2);
        expect(await store.count()).toBe(2);
        expect(await store.totalBytes()).toBe(200);
        for (const hash of hashes) expect(await store.has(hash)).toBe(true);
      } finally { deleteSpy.mockRestore(); }
    });

    it('opens zero readwrite transactions when evict is already under maxBytes', async () => {
      const hash = makeHash(new Uint8Array([42]));
      await store.put(hash, new Uint8Array(50));
      const txSpy = vi.spyOn(IDBDatabase.prototype, 'transaction');
      try {
        expect(await store.evict(100)).toBe(0);
        const rwTxns = txSpy.mock.calls.filter(([, mode]) => mode === 'readwrite');
        expect(rwTxns).toHaveLength(0);
      } finally {
        txSpy.mockRestore();
      }
    });

    it('reports evicted keys via onEvicted callback', async () => {
      const a = makeHash(Uint8Array.of(1));
      const b = makeHash(Uint8Array.of(2));
      await store.put(a, new Uint8Array(100));
      await new Promise(r => setTimeout(r, 20));
      await store.put(b, new Uint8Array(100));

      const evicted: string[] = [];
      expect(await store.evict(100, new Set(), { onEvicted: (keys) => evicted.push(...keys) })).toBe(1);
      expect(evicted).toEqual([toHex(a)]);
    });

    it('should return 0 when store is empty', async () => {
      const evicted = await store.evict(100);
      expect(evicted).toBe(0);
    });
  });

  it('coalesces concurrent get calls into one readonly transaction', async () => {
    const items = Array.from({ length: 8 }, (_, i) => {
      const data = new Uint8Array([i + 1, i + 10, i + 20]);
      return { hash: makeHash(data), data };
    });
    await store.putMany(items);
    const missing = makeHash(new Uint8Array([255, 254, 253]));

    const txSpy = vi.spyOn(IDBDatabase.prototype, 'transaction');
    try {
      const results = await Promise.all([
        ...items.map((item) => store.get(item.hash)),
        store.get(items[0]!.hash),
        store.get(missing),
      ]);
      expect(results.slice(0, items.length)).toEqual(items.map((item) => item.data));
      expect(results[items.length]).toEqual(items[0]!.data);
      // Duplicate concurrent waiters receive independent buffers
      expect(results[0]).not.toBe(results[items.length]);
      expect(results[items.length + 1]).toBeNull();
      const roTxns = txSpy.mock.calls.filter(([, mode]) => mode === 'readonly');
      expect(roTxns).toHaveLength(1);
    } finally {
      txSpy.mockRestore();
    }
  });

  it('normalizes Uint8Array subviews before storing to prevent backing-buffer bloat', async () => {
    const backing = new Uint8Array(64 * 1024);
    backing.set([11, 22, 33, 44], 1024);
    const sliceA = backing.subarray(1024, 1028);
    const sliceB = backing.subarray(2048, 2054);
    const hashA = makeHash(Uint8Array.of(91));
    const hashB = makeHash(Uint8Array.of(92));

    await store.put(hashA, sliceA);
    await store.putMany([{ hash: hashB, data: sliceB }]);

    const rawA = await (store as any).db.blobs.get(toHex(hashA));
    const rawB = await (store as any).db.blobs.get(toHex(hashB));
    expect(rawA.data.byteLength).toBe(4);
    expect(rawA.data.buffer.byteLength).toBe(4);
    expect(rawB.data.byteLength).toBe(6);
    expect(rawB.data.buffer.byteLength).toBe(6);
    expect(await store.get(hashA)).toEqual(new Uint8Array([11, 22, 33, 44]));
    expect(await store.totalBytes()).toBe(10);
  });

  it('coalesces concurrent put, has, sizeOf, and delete calls into single transactions', async () => {
    await store.count(); // warm DB open
    const items = Array.from({ length: 16 }, (_, i) => {
      const data = new Uint8Array(50 + i);
      data[0] = i + 1;
      return { hash: makeHash(data), data };
    });

    const txSpy = vi.spyOn(IDBDatabase.prototype, 'transaction');
    try {
      // Concurrent puts -> 1 rw txn
      const putResults = await Promise.all(items.map((item) => store.put(item.hash, item.data)));
      expect(putResults.every(Boolean)).toBe(true);
      expect(txSpy.mock.calls.filter(([, m]) => m === 'readwrite')).toHaveLength(1);

      txSpy.mockClear();
      // Concurrent has -> 1 ro txn on accesses only
      const missing = makeHash(new Uint8Array([250, 251]));
      const hasResults = await Promise.all([...items.map((i) => store.has(i.hash)), store.has(missing)]);
      expect(hasResults.slice(0, items.length).every(Boolean)).toBe(true);
      expect(hasResults[items.length]).toBe(false);
      expect(txSpy.mock.calls).toHaveLength(1);
      expect(txSpy.mock.calls[0]?.[0]).toBe('accesses');

      txSpy.mockClear();
      // Concurrent sizeOf -> 1 ro txn on accesses only
      const sizeResults = await Promise.all([...items.map((i) => store.sizeOf(i.hash)), store.sizeOf(missing)]);
      expect(sizeResults.slice(0, items.length)).toEqual(items.map((i) => i.data.byteLength));
      expect(sizeResults[items.length]).toBeNull();
      expect(txSpy.mock.calls).toHaveLength(1);
      expect(txSpy.mock.calls[0]?.[0]).toBe('accesses');

      txSpy.mockClear();
      // Concurrent deletes (including duplicate key) -> 1 rw txn, only first duplicate sees true
      const dupTarget = items[0]!.hash;
      const delResults = await Promise.all([
        store.delete(dupTarget),
        store.delete(dupTarget),
        ...items.slice(1).map((i) => store.delete(i.hash)),
        store.delete(missing),
      ]);
      expect(delResults[0]).toBe(true);
      expect(delResults[1]).toBe(false);
      expect(delResults.slice(2, 2 + items.length - 1).every(Boolean)).toBe(true);
      expect(delResults.at(-1)).toBe(false);
      expect(txSpy.mock.calls.filter(([, m]) => m === 'readwrite')).toHaveLength(1);
    } finally {
      txSpy.mockRestore();
    }

    expect(await store.getStats()).toEqual({ count: 0, bytes: 0 });
  });

  it('preserves strict FIFO ordering across mixed same-tick operations (including before DB open)', async () => {
    const a = makeHash(Uint8Array.of(101));
    const b = makeHash(Uint8Array.of(102));
    const d1 = new Uint8Array([1, 2, 3]);
    const d2 = new Uint8Array([4, 5, 6, 7]);

    // Mix put, get, has, delete, put, get in the same tick before DB is even opened.
    const [g0, p1, g1, h1, del1, h2, p2, g2, p3, clr, g3] = await Promise.all([
      store.get(a),
      store.put(a, d1),
      store.get(a),
      store.has(a),
      store.delete(a),
      store.has(a),
      store.put(a, d2),
      store.get(a),
      store.put(b, d1),
      store.clear(),
      store.get(b),
    ]);

    expect(g0).toBeNull();
    expect(p1).toBe(true);
    expect(g1).toEqual(d1);
    expect(h1).toBe(true);
    expect(del1).toBe(true);
    expect(h2).toBe(false);
    expect(p2).toBe(true);
    expect(g2).toEqual(d2);
    expect(p3).toBe(true);
    expect(clr).toBeUndefined();
    expect(g3).toBeNull();
    expect(await store.getStats()).toEqual({ count: 0, bytes: 0 });
  });

  it('folds pending lastAccess touches into subsequent put transactions without extra rw transactions', async () => {
    const a = makeHash(Uint8Array.of(111));
    const b = makeHash(Uint8Array.of(112));
    const c = makeHash(Uint8Array.of(113));
    await store.put(a, new Uint8Array(100));
    await new Promise(r => setTimeout(r, 20));
    await store.put(b, new Uint8Array(100));
    await new Promise(r => setTimeout(r, 20));

    // Reading `a` queues a pending lastAccess touch.
    expect(await store.get(a)).toEqual(new Uint8Array(100));

    // Putting `c` should fold `a`'s pending touch into the single put rw transaction.
    const txSpy = vi.spyOn(IDBDatabase.prototype, 'transaction');
    try {
      await store.put(c, new Uint8Array(100));
      const rwTxns = txSpy.mock.calls.filter(([, m]) => m === 'readwrite');
      expect(rwTxns).toHaveLength(1);
    } finally {
      txSpy.mockRestore();
    }

    // Evicting to 200 bytes must evict `b` (oldest) and keep `a` (touched) and `c` (newest).
    expect(await store.evict(200)).toBe(1);
    expect(await store.has(a)).toBe(true);
    expect(await store.has(b)).toBe(false);
    expect(await store.has(c)).toBe(true);
  });

  it('reads count() in O(1) via stats without scanning blobs', async () => {
    await store.putMany([
      { hash: makeHash(Uint8Array.of(1)), data: new Uint8Array(0) },
      { hash: makeHash(Uint8Array.of(2)), data: new Uint8Array(42) },
    ]);
    const countSpy = vi.spyOn(IDBObjectStore.prototype, 'count');
    try {
      expect(await store.count()).toBe(2);
      expect(await store.totalBytes()).toBe(42);
      expect(await store.getStats()).toEqual({ count: 2, bytes: 42 });
      expect(countSpy).not.toHaveBeenCalled();
    } finally {
      countSpy.mockRestore();
    }
  });

  it('resolves all waiters in a coalesced get batch within the same microtask turn', async () => {
    const misses = Array.from({ length: 6 }, (_, i) => makeHash(new Uint8Array([200 + i, i])));
    const batches: number[][] = [];
    let currentBatch: number[] | null = null;

    await Promise.all(misses.map((hash, index) =>
      store.get(hash).then((result) => {
        expect(result).toBeNull();
        if (!currentBatch) {
          currentBatch = [];
          const scheduled = currentBatch;
          queueMicrotask(() => {
            if (currentBatch === scheduled) currentBatch = null;
            batches.push(scheduled);
          });
        }
        currentBatch.push(index);
      }),
    ));
    await new Promise((r) => setTimeout(r, 0));

    expect(batches).toHaveLength(1);
    expect(batches[0]).toHaveLength(misses.length);
  });

  it('settles pending un-flushed microtask batches cleanly on close()', async () => {
    const hash = makeHash(Uint8Array.of(77));
    const pendingGet = store.get(hash);
    store.close();
    expect(await pendingGet).toBeNull();
  });

  it('waits for open/versionchange to finish before starting raw IDB transactions', async () => {
    const upgradeDbName = `${TEST_DB_NAME}-upgrade-race`;
    await DexieStore.deleteDatabase(upgradeDbName);

    // Seed a v4 database so opening DexieStore triggers an async v4 -> v5 versionchange transaction.
    const legacyDb = new Dexie(upgradeDbName);
    legacyDb.version(4).stores({
      blobs: '&hashHex, lastAccess',
      accesses: '&hashHex, lastAccess, [lastAccess+hashHex]',
      stats: '&id',
    });
    const seedEntries = Array.from({ length: 16 }, (_, i) => {
      const data = new Uint8Array([i + 1, i + 2, i + 3]);
      return { hashHex: toHex(makeHash(data)), data };
    });
    await legacyDb.open();
    await legacyDb.table('blobs').bulkPut(seedEntries.map(({ hashHex, data }) => ({ hashHex, data })));
    await legacyDb.table('accesses').bulkPut(
      seedEntries.map(({ hashHex, data }, i) => ({ hashHex, size: data.byteLength, lastAccess: 1000 + i })),
    );
    await legacyDb.table('stats').put({
      id: 'bytes',
      value: seedEntries.reduce((sum, e) => sum + e.data.byteLength, 0),
    });
    legacyDb.close();

    const errorSpy = vi.spyOn(console, 'error').mockImplementation(() => {});
    const upgradingStore = new DexieStore(upgradeDbName);
    try {
      const internalDb = (upgradingStore as unknown as { db: Dexie }).db;
      // Trigger staggered batches during the versionchange transaction, including
      // immediately after Dexie exposes `backendDB()` / `isOpen() === true` mid-upgrade.
      const extraWrites: Array<{ hash: Uint8Array; data: Uint8Array }> = Array.from({ length: 24 }, (_, i) => {
        const data = new Uint8Array(64).fill(i + 50);
        return { hash: makeHash(data), data };
      });

      const ops: Array<Promise<unknown>> = [
        upgradingStore.put(extraWrites[0]!.hash, extraWrites[0]!.data),
      ];

      // Poll across microtasks/macrotasks until open completes, dispatching writes
      // right when `db.isOpen()` flips true during `onupgradeneeded`.
      const racePoller = (async () => {
        let sawMidUpgradeOpen = false;
        for (let i = 1; i < extraWrites.length; i++) {
          await new Promise((r) => setTimeout(r, 0));
          if (internalDb.isOpen() && internalDb.backendDB()) {
            sawMidUpgradeOpen = true;
          }
          ops.push(upgradingStore.putMany([extraWrites[i]!]));
          ops.push(upgradingStore.get(extraWrites[0]!.hash));
        }
        return sawMidUpgradeOpen;
      })();

      await racePoller;
      const results = await Promise.all(ops);

      // First op and every putMany must succeed without InvalidStateError.
      expect(results[0]).toBe(true);
      for (let i = 1; i < results.length; i += 2) {
        expect(results[i]).toBe(true);
      }
      expect(errorSpy).not.toHaveBeenCalled();

      // Every seeded and newly written blob must be present and stats consistent.
      for (const { hash, data } of extraWrites) {
        expect(await upgradingStore.get(hash)).toEqual(data);
      }
      const stats = await upgradingStore.getStats();
      expect(stats.count).toBe(seedEntries.length + extraWrites.length);
    } finally {
      errorSpy.mockRestore();
      upgradingStore.close();
      await DexieStore.deleteDatabase(upgradeDbName);
    }
  });

  it('recovers when the cached backend throws InvalidStateError after external close', async () => {
    const hash1 = makeHash(Uint8Array.of(101, 102));
    const hash2 = makeHash(Uint8Array.of(103, 104));
    expect(await store.put(hash1, Uint8Array.of(101, 102))).toBe(true);

    // Simulate the browser closing the underlying IDBDatabase behind Dexie's back.
    const internalDb = (store as unknown as { db: Dexie }).db;
    const rawIdb = internalDb.backendDB()!;
    rawIdb.close();

    const errorSpy = vi.spyOn(console, 'error').mockImplementation(() => {});
    try {
      expect(await store.put(hash2, Uint8Array.of(103, 104))).toBe(true);
      expect(await store.get(hash1)).toEqual(Uint8Array.of(101, 102));
      expect(await store.get(hash2)).toEqual(Uint8Array.of(103, 104));
      expect(errorSpy).not.toHaveBeenCalled();
    } finally {
      errorSpy.mockRestore();
    }
  });
});
