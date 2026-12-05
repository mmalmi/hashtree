import {
  ACCESS_ORDER_INDEX,
  BLOB_BATCH_SIZE,
  normalizeBlobData,
  openIdbTransaction,
  type BlobAccessEntry,
  type BlobEntry,
  type StatsEntry,
} from './schema.js';

export interface PutRow {
  hashHex: string;
  data: Uint8Array;
}

export interface StoreStats {
  count: number;
  bytes: number;
}

export interface EvictBatchResult {
  finished: boolean;
  after: [number, string] | undefined;
  evictedKeys: string[];
  bytesRemoved: number;
}

export type PendingTouch = readonly [hashHex: string, lastAccess: number];

function compareHashHex(a: string, b: string): number {
  return a < b ? -1 : a > b ? 1 : 0;
}

function transactionError(tx: IDBTransaction, fallback: string): Error {
  return tx.error ?? new Error(fallback);
}

/**
 * Fetch multiple blobs in a single readonly IDB transaction and resolve the
 * entire batch together once every request finishes so downstream microtask
 * coalescers (e.g. Blossom `/blob/batch` on misses) observe all results in one turn.
 */
export function idbGetMany(
  idb: IDBDatabase,
  keys: readonly string[],
): Promise<Array<Uint8Array | null>> {
  if (keys.length === 0) return Promise.resolve([]);
  return new Promise<Array<Uint8Array | null>>((resolve, reject) => {
    const tx = openIdbTransaction(idb, 'blobs', 'readonly');
    const blobsStore = tx.objectStore('blobs');
    const results = new Array<Uint8Array | null>(keys.length).fill(null);
    let settled = false;
    let remaining = keys.length;

    const fail = (err: unknown) => {
      if (settled) return;
      settled = true;
      reject(err);
    };

    tx.onerror = () => fail(transactionError(tx, 'IndexedDB get transaction failed'));
    tx.onabort = () => fail(transactionError(tx, 'IndexedDB get transaction aborted'));

    try {
      for (let i = 0; i < keys.length; i++) {
        const req = blobsStore.get(keys[i]!);
        req.onsuccess = () => {
          if (settled) return;
          const entry = req.result as BlobEntry | undefined;
          results[i] = entry ? normalizeBlobData(entry.data) : null;
          if (--remaining === 0) {
            settled = true;
            resolve(results);
          }
        };
      }
    } catch (err) {
      try { tx.abort(); } catch { /* ignore */ }
      fail(err);
    }
  });
}

/**
 * Check existence of one or more keys in a single readonly IDB transaction
 * against the lightweight `accesses` store using `getKey()` (no value decode).
 */
export function idbHasMany(
  idb: IDBDatabase,
  keys: readonly string[],
  onResult: (index: number, exists: boolean) => void,
): Promise<void> {
  if (keys.length === 0) return Promise.resolve();
  return new Promise<void>((resolve, reject) => {
    const tx = openIdbTransaction(idb, 'accesses', 'readonly');
    const accStore = tx.objectStore('accesses');
    let settled = false;
    let remaining = keys.length;

    const fail = (err: unknown) => {
      if (settled) return;
      settled = true;
      reject(err);
    };

    tx.onerror = () => fail(transactionError(tx, 'IndexedDB has transaction failed'));
    tx.onabort = () => fail(transactionError(tx, 'IndexedDB has transaction aborted'));

    try {
      for (let i = 0; i < keys.length; i++) {
        const req = accStore.getKey(keys[i]!);
        req.onsuccess = () => {
          if (settled) return;
          onResult(i, req.result !== undefined);
          if (--remaining === 0) {
            settled = true;
            resolve();
          }
        };
      }
    } catch (err) {
      try { tx.abort(); } catch { /* ignore */ }
      fail(err);
    }
  });
}

/** Read byte sizes for one or more keys from `accesses` without loading payload bytes or touching LRU. */
export function idbGetSizes(
  idb: IDBDatabase,
  keys: readonly string[],
  onResult: (index: number, size: number | null) => void,
): Promise<void> {
  if (keys.length === 0) return Promise.resolve();
  return new Promise<void>((resolve, reject) => {
    const tx = openIdbTransaction(idb, 'accesses', 'readonly');
    const accStore = tx.objectStore('accesses');
    let settled = false;
    let remaining = keys.length;

    const fail = (err: unknown) => {
      if (settled) return;
      settled = true;
      reject(err);
    };

    tx.onerror = () => fail(transactionError(tx, 'IndexedDB sizeOf transaction failed'));
    tx.onabort = () => fail(transactionError(tx, 'IndexedDB sizeOf transaction aborted'));

    try {
      for (let i = 0; i < keys.length; i++) {
        const req = accStore.get(keys[i]!);
        req.onsuccess = () => {
          if (settled) return;
          const entry = req.result as BlobAccessEntry | undefined;
          onResult(i, typeof entry?.size === 'number' ? entry.size : null);
          if (--remaining === 0) {
            settled = true;
            resolve();
          }
        };
      }
    } catch (err) {
      try { tx.abort(); } catch { /* ignore */ }
      fail(err);
    }
  });
}

/**
 * Store normalized blobs, update `accesses` and `stats` (`value` + `count`),
 * and fold any disjoint pending `lastAccess` touches into one pipelined
 * readwrite transaction.
 */
export function idbPutMany(
  idb: IDBDatabase,
  rows: readonly PutRow[],
  lastAccess: number,
  pendingTouches: readonly PendingTouch[],
): Promise<void> {
  if (rows.length === 0) return Promise.resolve();
  const sortedRows = rows.length > 1
    ? [...rows].sort((a, b) => compareHashHex(a.hashHex, b.hashHex))
    : rows;

  return new Promise<void>((resolve, reject) => {
    const tx = openIdbTransaction(idb, ['blobs', 'accesses', 'stats'], 'readwrite');
    const blobsStore = tx.objectStore('blobs');
    const accStore = tx.objectStore('accesses');
    const statsStore = tx.objectStore('stats');

    let settled = false;
    let oldBytes = 0;
    let oldCount: number | undefined = 0;
    let deltaBytes = 0;
    let deltaCount = 0;
    let pendingReads = sortedRows.length + 1;

    const finish = (err?: unknown) => {
      if (settled) return;
      settled = true;
      if (err !== undefined) reject(err);
      else resolve();
    };

    tx.oncomplete = () => finish();
    tx.onerror = () => finish(transactionError(tx, 'IndexedDB putMany transaction failed'));
    tx.onabort = () => finish(transactionError(tx, 'IndexedDB putMany transaction aborted'));

    const maybeUpdateStats = () => {
      if (--pendingReads !== 0) return;
      if (oldCount === undefined) {
        const countReq = accStore.count();
        countReq.onsuccess = () => {
          statsStore.put({
            id: 'bytes',
            value: Math.max(0, oldBytes + deltaBytes),
            count: countReq.result,
          });
        };
        return;
      }
      if (deltaBytes !== 0 || deltaCount !== 0) {
        statsStore.put({
          id: 'bytes',
          value: Math.max(0, oldBytes + deltaBytes),
          count: Math.max(0, oldCount + deltaCount),
        });
      }
    };

    try {
      const statsReq = statsStore.get('bytes');
      statsReq.onsuccess = () => {
        const entry = statsReq.result as StatsEntry | undefined;
        if (entry) {
          oldBytes = entry.value ?? 0;
          oldCount = entry.count;
        }
        maybeUpdateStats();
      };

      // Queue all prior-size reads on `accesses` BEFORE any `accesses.put`.
      for (let i = 0; i < sortedRows.length; i++) {
        const row = sortedRows[i]!;
        const accReq = accStore.get(row.hashHex);
        accReq.onsuccess = () => {
          const prev = accReq.result as BlobAccessEntry | undefined;
          if (prev && typeof prev.size === 'number') {
            deltaBytes += row.data.byteLength - prev.size;
          } else {
            deltaBytes += row.data.byteLength;
            deltaCount += 1;
          }
          maybeUpdateStats();
        };
      }

      // Fold disjoint LRU touches into the same transaction (never resurrect deleted rows).
      for (let i = 0; i < pendingTouches.length; i++) {
        const [touchHash, touchTs] = pendingTouches[i]!;
        const touchReq = accStore.get(touchHash);
        touchReq.onsuccess = () => {
          const prev = touchReq.result as BlobAccessEntry | undefined;
          if (prev && prev.lastAccess < touchTs) {
            accStore.put({ hashHex: prev.hashHex, size: prev.size, lastAccess: touchTs });
          }
        };
      }

      // Pipeline all blob writes grouped by object store.
      for (let i = 0; i < sortedRows.length; i++) {
        const row = sortedRows[i]!;
        blobsStore.put({ hashHex: row.hashHex, data: row.data });
      }

      // Pipeline all access writes strictly after the prior-size reads queued above.
      for (let i = 0; i < sortedRows.length; i++) {
        const row = sortedRows[i]!;
        accStore.put({
          hashHex: row.hashHex,
          size: row.data.byteLength,
          lastAccess,
        });
      }
    } catch (err) {
      try { tx.abort(); } catch { /* ignore */ }
      finish(err);
    }
  });
}

/**
 * Delete one or more unique keys atomically in one readwrite transaction,
 * folding any disjoint pending `lastAccess` touches and returning per-key
 * existence flags matching `keys` order.
 */
export function idbDeleteMany(
  idb: IDBDatabase,
  keys: readonly string[],
  pendingTouches: readonly PendingTouch[],
): Promise<boolean[]> {
  if (keys.length === 0) return Promise.resolve([]);
  return new Promise<boolean[]>((resolve, reject) => {
    const tx = openIdbTransaction(idb, ['blobs', 'accesses', 'stats'], 'readwrite');
    const blobsStore = tx.objectStore('blobs');
    const accStore = tx.objectStore('accesses');
    const statsStore = tx.objectStore('stats');

    const existed = new Array<boolean>(keys.length).fill(false);
    let settled = false;
    let oldBytes = 0;
    let oldCount: number | undefined = 0;
    let removedBytes = 0;
    let removedCount = 0;
    let pendingReads = keys.length + 1;

    const finish = (err?: unknown) => {
      if (settled) return;
      settled = true;
      if (err !== undefined) reject(err);
      else resolve(existed);
    };

    tx.oncomplete = () => finish();
    tx.onerror = () => finish(transactionError(tx, 'IndexedDB delete transaction failed'));
    tx.onabort = () => finish(transactionError(tx, 'IndexedDB delete transaction aborted'));

    const maybeUpdateStats = () => {
      if (--pendingReads !== 0 || removedCount === 0) return;
      if (oldCount === undefined) {
        const countReq = accStore.count();
        countReq.onsuccess = () => {
          statsStore.put({
            id: 'bytes',
            value: Math.max(0, oldBytes - removedBytes),
            count: countReq.result,
          });
        };
        return;
      }
      statsStore.put({
        id: 'bytes',
        value: Math.max(0, oldBytes - removedBytes),
        count: Math.max(0, oldCount - removedCount),
      });
    };

    try {
      const statsReq = statsStore.get('bytes');
      statsReq.onsuccess = () => {
        const entry = statsReq.result as StatsEntry | undefined;
        if (entry) {
          oldBytes = entry.value ?? 0;
          oldCount = entry.count;
        }
        maybeUpdateStats();
      };

      for (let i = 0; i < keys.length; i++) {
        const hashHex = keys[i]!;
        const accReq = accStore.get(hashHex);
        accReq.onsuccess = () => {
          const entry = accReq.result as BlobAccessEntry | undefined;
          if (entry && typeof entry.size === 'number') {
            existed[i] = true;
            removedBytes += entry.size;
            removedCount += 1;
            blobsStore.delete(hashHex);
            accStore.delete(hashHex);
          }
          maybeUpdateStats();
        };
      }

      for (let i = 0; i < pendingTouches.length; i++) {
        const [touchHash, touchTs] = pendingTouches[i]!;
        const touchReq = accStore.get(touchHash);
        touchReq.onsuccess = () => {
          const prev = touchReq.result as BlobAccessEntry | undefined;
          if (prev && prev.lastAccess < touchTs) {
            accStore.put({ hashHex: prev.hashHex, size: prev.size, lastAccess: touchTs });
          }
        };
      }
    } catch (err) {
      try { tx.abort(); } catch { /* ignore */ }
      finish(err);
    }
  });
}

/** Flush pending LRU timestamps on `accesses` only (never resurrects deleted rows). */
export function idbTouchLastAccess(
  idb: IDBDatabase,
  touches: readonly PendingTouch[],
): Promise<void> {
  if (touches.length === 0) return Promise.resolve();
  return new Promise<void>((resolve, reject) => {
    const tx = openIdbTransaction(idb, 'accesses', 'readwrite');
    const accStore = tx.objectStore('accesses');
    let settled = false;

    const finish = (err?: unknown) => {
      if (settled) return;
      settled = true;
      if (err !== undefined) reject(err);
      else resolve();
    };

    tx.oncomplete = () => finish();
    tx.onerror = () => finish(transactionError(tx, 'IndexedDB lastAccess flush failed'));
    tx.onabort = () => finish(transactionError(tx, 'IndexedDB lastAccess flush aborted'));

    try {
      for (let i = 0; i < touches.length; i++) {
        const [hashHex, lastAccess] = touches[i]!;
        const req = accStore.get(hashHex);
        req.onsuccess = () => {
          const entry = req.result as BlobAccessEntry | undefined;
          if (entry && entry.lastAccess < lastAccess) {
            accStore.put({ hashHex: entry.hashHex, size: entry.size, lastAccess });
          }
        };
      }
    } catch (err) {
      try { tx.abort(); } catch { /* ignore */ }
      finish(err);
    }
  });
}

/** Read O(1) `{ count, bytes }` from `stats`, falling back to `accesses.count()` only if `count` is missing. */
export async function idbReadStats(idb: IDBDatabase): Promise<StoreStats> {
  const row = await new Promise<StatsEntry | undefined>((resolve, reject) => {
    const tx = openIdbTransaction(idb, 'stats', 'readonly');
    const req = tx.objectStore('stats').get('bytes');
    let settled = false;
    req.onsuccess = () => {
      if (settled) return;
      settled = true;
      resolve(req.result as StatsEntry | undefined);
    };
    tx.onerror = () => {
      if (settled) return;
      settled = true;
      reject(transactionError(tx, 'IndexedDB stats read failed'));
    };
    tx.onabort = () => {
      if (settled) return;
      settled = true;
      reject(transactionError(tx, 'IndexedDB stats read aborted'));
    };
  });

  if (!row) {
    return { count: 0, bytes: 0 };
  }
  if (typeof row.count === 'number') {
    return { count: row.count, bytes: row.value ?? 0 };
  }
  const fallbackCount = await new Promise<number>((resolve, reject) => {
    const tx = openIdbTransaction(idb, 'accesses', 'readonly');
    const req = tx.objectStore('accesses').count();
    let settled = false;
    req.onsuccess = () => {
      if (settled) return;
      settled = true;
      resolve(req.result);
    };
    tx.onerror = () => {
      if (settled) return;
      settled = true;
      reject(transactionError(tx, 'IndexedDB count fallback failed'));
    };
    tx.onabort = () => {
      if (settled) return;
      settled = true;
      reject(transactionError(tx, 'IndexedDB count fallback aborted'));
    };
  });
  return { count: fallbackCount, bytes: row.value ?? 0 };
}

/** Read all stored hashHex primary keys from the lightweight `accesses` store. */
export function idbAllKeys(idb: IDBDatabase): Promise<string[]> {
  return new Promise<string[]>((resolve, reject) => {
    const tx = openIdbTransaction(idb, 'accesses', 'readonly');
    const req = tx.objectStore('accesses').getAllKeys();
    let settled = false;
    req.onsuccess = () => {
      if (settled) return;
      settled = true;
      resolve(req.result as string[]);
    };
    tx.onerror = () => {
      if (settled) return;
      settled = true;
      reject(transactionError(tx, 'IndexedDB keys transaction failed'));
    };
    tx.onabort = () => {
      if (settled) return;
      settled = true;
      reject(transactionError(tx, 'IndexedDB keys transaction aborted'));
    };
  });
}

/** Clear `stats`, `blobs`, and `accesses` atomically in one readwrite transaction. */
export function idbClearAll(idb: IDBDatabase): Promise<void> {
  return new Promise<void>((resolve, reject) => {
    const tx = openIdbTransaction(idb, ['blobs', 'accesses', 'stats'], 'readwrite');
    let settled = false;

    const finish = (err?: unknown) => {
      if (settled) return;
      settled = true;
      if (err !== undefined) reject(err);
      else resolve();
    };

    tx.oncomplete = () => finish();
    tx.onerror = () => finish(transactionError(tx, 'IndexedDB clear transaction failed'));
    tx.onabort = () => finish(transactionError(tx, 'IndexedDB clear transaction aborted'));

    try {
      tx.objectStore('stats').clear();
      tx.objectStore('blobs').clear();
      tx.objectStore('accesses').clear();
    } catch (err) {
      try { tx.abort(); } catch { /* ignore */ }
      finish(err);
    }
  });
}

/**
 * Evict one bounded batch (at most `BLOB_BATCH_SIZE` entries) in LRU order,
 * optionally applying pending LRU touches before scanning `[lastAccess+hashHex]`.
 */
export function idbEvictBatch(
  idb: IDBDatabase,
  maxBytes: number,
  protectedHashes: ReadonlySet<string>,
  after: [number, string] | undefined,
  pendingTouches: readonly PendingTouch[],
): Promise<EvictBatchResult> {
  return new Promise<EvictBatchResult>((resolve, reject) => {
    const tx = openIdbTransaction(idb, ['blobs', 'accesses', 'stats'], 'readwrite');
    const blobsStore = tx.objectStore('blobs');
    const accStore = tx.objectStore('accesses');
    const statsStore = tx.objectStore('stats');
    const lruIndex = accStore.index(ACCESS_ORDER_INDEX);

    let settled = false;
    let currentBytes = 0;
    let currentCount: number | undefined = 0;
    let nextAfter = after;
    const evictedKeys: string[] = [];
    let bytesRemoved = 0;
    let finished = true;

    const complete = (err?: unknown) => {
      if (settled) return;
      settled = true;
      if (err !== undefined) reject(err);
      else resolve({ finished, after: nextAfter, evictedKeys, bytesRemoved });
    };

    tx.oncomplete = () => complete();
    tx.onerror = () => complete(transactionError(tx, 'IndexedDB evict transaction failed'));
    tx.onabort = () => complete(transactionError(tx, 'IndexedDB evict transaction aborted'));

    const processPage = (page: BlobAccessEntry[]) => {
      if (currentBytes <= maxBytes) {
        finished = true;
        return;
      }
      for (let i = 0; i < page.length; i++) {
        const entry = page[i]!;
        nextAfter = [entry.lastAccess, entry.hashHex];
        if (entry.size === undefined || protectedHashes.has(entry.hashHex)) continue;
        evictedKeys.push(entry.hashHex);
        bytesRemoved += entry.size;
        if (currentBytes - bytesRemoved <= maxBytes) break;
      }
      if (evictedKeys.length > 0) {
        const deleteOrder = evictedKeys.length > 1
          ? [...evictedKeys].sort(compareHashHex)
          : evictedKeys;
        for (let i = 0; i < deleteOrder.length; i++) {
          blobsStore.delete(deleteOrder[i]!);
        }
        for (let i = 0; i < deleteOrder.length; i++) {
          accStore.delete(deleteOrder[i]!);
        }
        const nextBytes = Math.max(0, currentBytes - bytesRemoved);
        if (currentCount === undefined) {
          const countReq = accStore.count();
          countReq.onsuccess = () => {
            statsStore.put({ id: 'bytes', value: nextBytes, count: countReq.result });
          };
        } else {
          statsStore.put({
            id: 'bytes',
            value: nextBytes,
            count: Math.max(0, currentCount - evictedKeys.length),
          });
        }
      }
      finished = currentBytes - bytesRemoved <= maxBytes || page.length < BLOB_BATCH_SIZE;
    };

    try {
      const range = after ? IDBKeyRange.lowerBound(after, true) : undefined;

      if (pendingTouches.length === 0) {
        // Pipeline stats read + LRU index page scan in parallel.
        let pending = 2;
        let page: BlobAccessEntry[] = [];
        const maybeProcess = () => {
          if (--pending === 0) processPage(page);
        };

        const statsReq = statsStore.get('bytes');
        statsReq.onsuccess = () => {
          const entry = statsReq.result as StatsEntry | undefined;
          if (entry) {
            currentBytes = entry.value ?? 0;
            currentCount = entry.count;
          }
          maybeProcess();
        };

        const pageReq = lruIndex.getAll(range, BLOB_BATCH_SIZE);
        pageReq.onsuccess = () => {
          page = pageReq.result as BlobAccessEntry[];
          maybeProcess();
        };
      } else {
        // Apply pending touches first so the compound LRU index reflects recent reads
        // before scanning the eviction page in the same transaction.
        let pending = pendingTouches.length + 1;
        const afterTouches = () => {
          if (--pending !== 0) return;
          if (currentBytes <= maxBytes) {
            finished = true;
            return;
          }
          const pageReq = lruIndex.getAll(range, BLOB_BATCH_SIZE);
          pageReq.onsuccess = () => {
            processPage(pageReq.result as BlobAccessEntry[]);
          };
        };

        const statsReq = statsStore.get('bytes');
        statsReq.onsuccess = () => {
          const entry = statsReq.result as StatsEntry | undefined;
          if (entry) {
            currentBytes = entry.value ?? 0;
            currentCount = entry.count;
          }
          afterTouches();
        };

        for (let i = 0; i < pendingTouches.length; i++) {
          const [touchHash, touchTs] = pendingTouches[i]!;
          const touchReq = accStore.get(touchHash);
          touchReq.onsuccess = () => {
            const prev = touchReq.result as BlobAccessEntry | undefined;
            if (prev && prev.lastAccess < touchTs) {
              accStore.put({ hashHex: prev.hashHex, size: prev.size, lastAccess: touchTs });
            }
            afterTouches();
          };
        }
      }
    } catch (err) {
      try { tx.abort(); } catch { /* ignore */ }
      complete(err);
    }
  });
}
