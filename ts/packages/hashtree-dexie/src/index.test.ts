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

  describe('putMany', () => {
    it('stores several blobs in a single transaction', async () => {
      const entries = Array.from({ length: 40 }, (_, index) => {
        const data = new TextEncoder().encode(`entry ${index}`);
        return { hash: makeHash(Uint8Array.from([index, 7, ...data])), data };
      });
      const db = (store as unknown as { db: { transaction: (...args: unknown[]) => unknown } }).db;
      const transaction = vi.spyOn(db, 'transaction');

      await expect(store.putMany(entries)).resolves.toBe(true);

      expect(transaction).toHaveBeenCalledTimes(1);
      transaction.mockRestore();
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
      const bulkGet = vi.spyOn(db.blobs, 'bulkGet');
      const blobDeletes = vi.spyOn(db.blobs, 'bulkDelete');
      const accessDeletes = vi.spyOn(db.accesses, 'bulkDelete');
      try {
        expect(await store.totalBytes()).toBe(26175);
        expect(getAll).not.toHaveBeenCalled();
        expect(await store.evict(0, protectedHashes)).toBe(100);
        expect(bulkGet).not.toHaveBeenCalled();
        expect(getAll.mock.contexts.some(table => (table as IDBObjectStore).name === 'blobs')).toBe(false);
        expect(blobDeletes.mock.calls.length).toBeLessThan(10);
        expect(blobDeletes.mock.calls).toEqual(accessDeletes.mock.calls);
        expect(await db.accesses.count()).toBe(50);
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
      const failed = vi.spyOn(db.accesses, 'bulkDelete').mockRejectedValueOnce(new Error('metadata failure'));
      try {
        expect(await store.evict(0)).toBe(0);
        expect(await db.accesses.count()).toBe(2);
        expect(await store.totalBytes()).toBe(200);
        for (const hash of hashes) expect(await store.has(hash)).toBe(true);
      } finally { failed.mockRestore(); }
    });

    it('should return 0 when store is empty', async () => {
      const evicted = await store.evict(100);
      expect(evicted).toBe(0);
    });
  });

  it('coalesces concurrent get calls into one bulkGet transaction', async () => {
    const items = Array.from({ length: 8 }, (_, i) => {
      const data = new Uint8Array([i + 1, i + 10, i + 20]);
      return { hash: makeHash(data), data };
    });
    for (const item of items) {
      await store.put(item.hash, item.data);
    }
    const missing = makeHash(new Uint8Array([255, 254, 253]));

    const db = (store as any).db;
    const bulkGetSpy = vi.spyOn(db.blobs, 'bulkGet');
    const singleGetSpy = vi.spyOn(db.blobs, 'get');
    try {
      const results = await Promise.all([
        ...items.map((item) => store.get(item.hash)),
        store.get(missing),
      ]);
      expect(results.slice(0, items.length)).toEqual(items.map((item) => item.data));
      expect(results[items.length]).toBeNull();
      expect(bulkGetSpy).toHaveBeenCalledTimes(1);
      expect(singleGetSpy).not.toHaveBeenCalled();
    } finally {
      bulkGetSpy.mockRestore();
      singleGetSpy.mockRestore();
    }
  });
});
