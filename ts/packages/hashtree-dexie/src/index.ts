/**
 * Dexie-based IndexedDB store for hashtree blobs
 * Uses Dexie for robust open/upgrade/versionchange handling and native
 * pipelined IndexedDB transactions with microtask batch coalescing on hot paths.
 */
import Dexie from 'dexie';
import type { Store, Hash } from '@hashtree/core';
import { toHex, fromHex } from '@hashtree/core';
import { HashTreeDB, normalizeBlobData } from './schema.js';
import {
  idbAllKeys,
  idbClearAll,
  idbDeleteMany,
  idbEvictBatch,
  idbGetMany,
  idbGetSizes,
  idbHasMany,
  idbPutMany,
  idbReadStats,
  idbTouchLastAccess,
  type PendingTouch,
  type PutRow,
  type StoreStats,
} from './idbOps.js';

export interface EvictOptions {
  onEvicted?: (hashHexes: readonly string[]) => void;
}

export type { StoreStats };

const LAST_ACCESS_FLUSH_DELAY_MS = 50;
const MAX_COALESCED_PUT_ITEMS = 256;
const MAX_COALESCED_PUT_BYTES = 4 * 1024 * 1024;

type PendingGetBatch = {
  kind: 'get';
  entries: Map<string, Array<(data: Uint8Array | null) => void>>;
};

type PendingHasBatch = {
  kind: 'has';
  entries: Map<string, Array<(exists: boolean) => void>>;
};

type PendingSizeOfBatch = {
  kind: 'sizeOf';
  entries: Map<string, Array<(size: number | null) => void>>;
};

type PendingPutBatch = {
  kind: 'put';
  entries: Map<string, Uint8Array>;
  waiters: Array<(ok: boolean) => void>;
  totalBytes: number;
};

type PendingDeleteBatch = {
  kind: 'delete';
  entries: Map<string, Array<(deleted: boolean) => void>>;
};

type PendingBatch =
  | PendingGetBatch
  | PendingHasBatch
  | PendingSizeOfBatch
  | PendingPutBatch
  | PendingDeleteBatch;

/**
 * Dexie-based Store implementation
 * Drop-in replacement for IndexedDBStore with better error handling
 */
export class DexieStore implements Store {
  private db: HashTreeDB;
  private closed = false;
  private readyBackend: IDBDatabase | null = null;
  private openPromise: Promise<IDBDatabase> | null = null;
  private pendingLastAccessUpdates = new Map<string, number>();
  private lastAccessFlushPromise: Promise<void> | null = null;
  private pendingEviction: Promise<unknown> = Promise.resolve();
  private lastAccessFlushTimer: ReturnType<typeof setTimeout> | null = null;
  private pendingBatch: PendingBatch | null = null;

  constructor(dbName: string = 'hashtree') {
    this.db = new HashTreeDB(dbName);
    this.db.on('close', () => {
      this.readyBackend = null;
    });
  }

  private getOpenBackendSync(): IDBDatabase | null {
    if (this.closed || this.openPromise) return null;
    const idb = this.readyBackend;
    if (!idb || this.db.backendDB() !== idb || !this.db.isOpen()) {
      this.readyBackend = null;
      return null;
    }
    return idb;
  }

  private ensureBackend(): Promise<IDBDatabase> {
    if (this.closed) {
      return Promise.reject(new Error('DexieStore is closed'));
    }
    const idb = this.getOpenBackendSync();
    if (idb) return Promise.resolve(idb);
    if (!this.openPromise) {
      this.readyBackend = null;
      this.openPromise = this.db
        .open()
        .then(() => {
          if (this.closed) {
            throw new Error('DexieStore is closed');
          }
          const opened = this.db.backendDB();
          if (!opened) {
            throw new Error('IndexedDB backend is not open');
          }
          this.readyBackend = opened;
          return opened;
        })
        .finally(() => {
          this.openPromise = null;
        });
    }
    return this.openPromise;
  }

  private isRetryableBackendStateError(err: unknown): boolean {
    if (this.closed) return false;
    const name = err && typeof err === 'object' && 'name' in err
      ? String((err as { name?: unknown }).name)
      : '';
    return name === 'InvalidStateError' || name === 'DatabaseClosedError';
  }

  private recoverBackendAndRun<T>(
    failedBackend: IDBDatabase,
    operation: (idb: IDBDatabase) => Promise<T>,
  ): Promise<T> {
    if (this.readyBackend === failedBackend) {
      this.readyBackend = null;
    }
    if (!this.openPromise && this.db.backendDB() === failedBackend && this.db.isOpen()) {
      this.db.close({ disableAutoOpen: false });
    }
    return this.ensureBackend().then(operation);
  }

  private runWithBackend<T>(operation: (idb: IDBDatabase) => Promise<T>): Promise<T> {
    const idb = this.getOpenBackendSync();
    if (idb) {
      let attempt: Promise<T>;
      try {
        attempt = operation(idb);
      } catch (err) {
        if (!this.isRetryableBackendStateError(err)) {
          return Promise.reject(err);
        }
        return this.recoverBackendAndRun(idb, operation);
      }
      return attempt.catch((err) => {
        if (!this.isRetryableBackendStateError(err)) {
          throw err;
        }
        return this.recoverBackendAndRun(idb, operation);
      });
    }
    return this.ensureBackend().then(operation);
  }

  private scheduleLastAccessTouch(hashHex: string): void {
    if (this.closed) return;
    this.pendingLastAccessUpdates.set(hashHex, Date.now());
    if (this.lastAccessFlushTimer !== null) {
      return;
    }

    this.lastAccessFlushTimer = setTimeout(() => {
      this.lastAccessFlushTimer = null;
      void this.flushPendingLastAccessUpdates();
    }, LAST_ACCESS_FLUSH_DELAY_MS);
  }

  private drainPendingTouches(exclude?: ReadonlyMap<string, unknown>): PendingTouch[] {
    if (this.lastAccessFlushTimer !== null) {
      clearTimeout(this.lastAccessFlushTimer);
      this.lastAccessFlushTimer = null;
    }
    if (this.pendingLastAccessUpdates.size === 0) {
      return [];
    }
    const touches: PendingTouch[] = [];
    for (const [hashHex, ts] of this.pendingLastAccessUpdates) {
      if (!exclude?.has(hashHex)) {
        touches.push([hashHex, ts]);
      }
    }
    this.pendingLastAccessUpdates.clear();
    return touches;
  }

  private restorePendingTouches(touches: readonly PendingTouch[]): void {
    if (this.closed || touches.length === 0) return;
    for (let i = 0; i < touches.length; i++) {
      const [hashHex, ts] = touches[i]!;
      const existing = this.pendingLastAccessUpdates.get(hashHex);
      if (existing === undefined || ts > existing) {
        this.pendingLastAccessUpdates.set(hashHex, ts);
      }
    }
    if (this.lastAccessFlushTimer === null && this.pendingLastAccessUpdates.size > 0) {
      this.lastAccessFlushTimer = setTimeout(() => {
        this.lastAccessFlushTimer = null;
        void this.flushPendingLastAccessUpdates();
      }, LAST_ACCESS_FLUSH_DELAY_MS);
    }
  }

  private async flushPendingLastAccessUpdates(): Promise<void> {
    if (this.lastAccessFlushTimer !== null) {
      clearTimeout(this.lastAccessFlushTimer);
      this.lastAccessFlushTimer = null;
    }

    if (this.lastAccessFlushPromise) {
      await this.lastAccessFlushPromise;
      if (this.pendingLastAccessUpdates.size === 0) {
        return;
      }
    }

    if (this.closed || this.pendingLastAccessUpdates.size === 0) {
      return;
    }

    const touches = this.drainPendingTouches();
    if (touches.length === 0) return;

    const pending = this.runWithBackend((idb) => idbTouchLastAccess(idb, touches))
      .catch((e) => {
        if (!this.closed) {
          console.error('[DexieStore] lastAccess flush error:', e);
        }
      })
      .finally(() => {
        this.lastAccessFlushPromise = null;
      });

    this.lastAccessFlushPromise = pending;
    await pending;

    if (!this.closed && this.pendingLastAccessUpdates.size > 0) {
      await this.flushPendingLastAccessUpdates();
    }
  }

  private scheduleBatchFlush(batch: PendingBatch): void {
    queueMicrotask(() => {
      if (this.pendingBatch === batch) {
        this.pendingBatch = null;
        this.dispatchBatch(batch);
      }
    });
  }

  /**
   * Seal and dispatch any currently open microtask batch before starting an
   * operation of another kind, preserving strict FIFO transaction order.
   */
  private sealPendingBatch(): void {
    const batch = this.pendingBatch;
    if (!batch) return;
    this.pendingBatch = null;
    this.dispatchBatch(batch);
  }

  private dispatchBatch(batch: PendingBatch): void {
    switch (batch.kind) {
      case 'get':
        this.dispatchGetBatch(batch);
        break;
      case 'has':
        this.dispatchHasBatch(batch);
        break;
      case 'sizeOf':
        this.dispatchSizeOfBatch(batch);
        break;
      case 'put':
        this.dispatchPutBatch(batch);
        break;
      case 'delete':
        this.dispatchDeleteBatch(batch);
        break;
    }
  }

  private dispatchGetBatch(batch: PendingGetBatch): void {
    const keys = Array.from(batch.entries.keys());
    void this.runWithBackend((idb) => idbGetMany(idb, keys))
      .then((results) => {
        for (let i = 0; i < keys.length; i++) {
          const hashHex = keys[i]!;
          const waiters = batch.entries.get(hashHex)!;
          const data = results[i] ?? null;
          if (!data) {
            for (let j = 0; j < waiters.length; j++) waiters[j]!(null);
            continue;
          }
          this.scheduleLastAccessTouch(hashHex);
          for (let j = 0; j < waiters.length; j++) {
            waiters[j]!(j === 0 ? data : new Uint8Array(data));
          }
        }
      })
      .catch((e) => {
        console.error('[DexieStore] get error:', e);
        for (const waiters of batch.entries.values()) {
          for (let j = 0; j < waiters.length; j++) waiters[j]!(null);
        }
      });
  }

  private dispatchHasBatch(batch: PendingHasBatch): void {
    const keys = Array.from(batch.entries.keys());
    const results = new Array<boolean>(keys.length).fill(false);
    void this.runWithBackend((idb) =>
      idbHasMany(idb, keys, (index, exists) => {
        results[index] = exists;
      }),
    ).then(() => {
      for (let i = 0; i < keys.length; i++) {
        const waiters = batch.entries.get(keys[i]!)!;
        const exists = results[i]!;
        for (let j = 0; j < waiters.length; j++) waiters[j]!(exists);
      }
    }).catch((e) => {
      console.error('[DexieStore] has error:', e);
      for (const waiters of batch.entries.values()) {
        for (let j = 0; j < waiters.length; j++) waiters[j]!(false);
      }
    });
  }

  private dispatchSizeOfBatch(batch: PendingSizeOfBatch): void {
    const keys = Array.from(batch.entries.keys());
    const results = new Array<number | null>(keys.length).fill(null);
    void this.runWithBackend((idb) =>
      idbGetSizes(idb, keys, (index, size) => {
        results[index] = size;
      }),
    ).then(() => {
      for (let i = 0; i < keys.length; i++) {
        const waiters = batch.entries.get(keys[i]!)!;
        const size = results[i]!;
        for (let j = 0; j < waiters.length; j++) waiters[j]!(size);
      }
    }).catch((e) => {
      console.error('[DexieStore] sizeOf error:', e);
      for (const waiters of batch.entries.values()) {
        for (let j = 0; j < waiters.length; j++) waiters[j]!(null);
      }
    });
  }

  private dispatchPutBatch(batch: PendingPutBatch): void {
    const lastAccess = Date.now();
    const rows: PutRow[] = [];
    for (const [hashHex, data] of batch.entries) {
      rows.push({ hashHex, data });
    }
    const touches = this.drainPendingTouches(batch.entries);
    void this.runWithBackend((idb) => idbPutMany(idb, rows, lastAccess, touches))
      .then(() => {
        for (let i = 0; i < batch.waiters.length; i++) batch.waiters[i]!(true);
      })
      .catch((e) => {
        this.restorePendingTouches(touches);
        console.error('[DexieStore] putMany error:', e);
        for (let i = 0; i < batch.waiters.length; i++) batch.waiters[i]!(false);
      });
  }

  private dispatchDeleteBatch(batch: PendingDeleteBatch): void {
    const keys = Array.from(batch.entries.keys());
    const touches = this.drainPendingTouches(batch.entries);
    void this.runWithBackend((idb) => idbDeleteMany(idb, keys, touches))
      .then((existed) => {
        for (let i = 0; i < keys.length; i++) {
          const waiters = batch.entries.get(keys[i]!)!;
          const deleted = existed[i]!;
          for (let j = 0; j < waiters.length; j++) {
            // If concurrent callers deleted the same key in one batch, only the first observes true.
            waiters[j]!(j === 0 && deleted);
          }
        }
      })
      .catch((e) => {
        this.restorePendingTouches(touches);
        console.error('[DexieStore] delete error:', e);
        for (const waiters of batch.entries.values()) {
          for (let j = 0; j < waiters.length; j++) waiters[j]!(false);
        }
      });
  }

  put(hash: Hash, data: Uint8Array): Promise<boolean> {
    return this.putByHex(toHex(hash), data);
  }

  putByHex(hashHex: string, data: Uint8Array): Promise<boolean> {
    const normalized = normalizeBlobData(data);
    return new Promise<boolean>((resolve) => {
      if (this.pendingBatch && this.pendingBatch.kind !== 'put') {
        this.sealPendingBatch();
      }
      let batch = this.pendingBatch as PendingPutBatch | null;
      if (
        batch
        && (batch.entries.size >= MAX_COALESCED_PUT_ITEMS
          || (batch.totalBytes > 0 && batch.totalBytes + normalized.byteLength > MAX_COALESCED_PUT_BYTES))
      ) {
        this.sealPendingBatch();
        batch = null;
      }
      if (!batch) {
        batch = { kind: 'put', entries: new Map(), waiters: [], totalBytes: 0 };
        this.pendingBatch = batch;
        this.scheduleBatchFlush(batch);
      }
      const prev = batch.entries.get(hashHex);
      if (prev) {
        batch.totalBytes -= prev.byteLength;
      }
      batch.entries.set(hashHex, normalized);
      batch.totalBytes += normalized.byteLength;
      batch.waiters.push(resolve);
    });
  }

  /**
   * Store several blobs in one transaction. Existing entries are replaced.
   * @returns true when every entry was stored, false when the write failed
   */
  putMany(entries: ReadonlyArray<{ hash: Hash; data: Uint8Array }>): Promise<boolean> {
    if (entries.length === 0) {
      return Promise.resolve(true);
    }
    const hexEntries = new Array<{ hashHex: string; data: Uint8Array }>(entries.length);
    for (let i = 0; i < entries.length; i++) {
      const entry = entries[i]!;
      hexEntries[i] = { hashHex: toHex(entry.hash), data: entry.data };
    }
    return this.putManyByHex(hexEntries);
  }

  async putManyByHex(entries: ReadonlyArray<{ hashHex: string; data: Uint8Array }>): Promise<boolean> {
    if (entries.length === 0) {
      return true;
    }
    this.sealPendingBatch();
    const lastAccess = Date.now();
    const deduped = new Map<string, Uint8Array>();
    for (let i = 0; i < entries.length; i++) {
      const entry = entries[i]!;
      deduped.set(entry.hashHex, normalizeBlobData(entry.data));
    }
    const rows: PutRow[] = [];
    for (const [hashHex, data] of deduped) {
      rows.push({ hashHex, data });
    }
    const touches = this.drainPendingTouches(deduped);
    try {
      await this.runWithBackend((idb) => idbPutMany(idb, rows, lastAccess, touches));
      return true;
    } catch (e) {
      this.restorePendingTouches(touches);
      console.error('[DexieStore] putMany error:', e);
      return false;
    }
  }

  get(hash: Hash): Promise<Uint8Array | null> {
    if (!hash) return Promise.resolve(null);
    return this.getByHex(toHex(hash));
  }

  getByHex(hashHex: string): Promise<Uint8Array | null> {
    if (!hashHex) return Promise.resolve(null);
    return new Promise<Uint8Array | null>((resolve) => {
      if (this.pendingBatch && this.pendingBatch.kind !== 'get') {
        this.sealPendingBatch();
      }
      let batch = this.pendingBatch as PendingGetBatch | null;
      if (!batch) {
        batch = { kind: 'get', entries: new Map() };
        this.pendingBatch = batch;
        this.scheduleBatchFlush(batch);
      }
      let waiters = batch.entries.get(hashHex);
      if (!waiters) {
        waiters = [];
        batch.entries.set(hashHex, waiters);
      }
      waiters.push(resolve);
    });
  }

  getMany(hashes: readonly Hash[]): Promise<Array<Uint8Array | null>> {
    if (hashes.length === 0) return Promise.resolve([]);
    return Promise.all(hashes.map((hash) => this.get(hash)));
  }

  has(hash: Hash): Promise<boolean> {
    if (!hash) return Promise.resolve(false);
    return this.hasByHex(toHex(hash));
  }

  hasByHex(hashHex: string): Promise<boolean> {
    if (!hashHex) return Promise.resolve(false);
    return new Promise<boolean>((resolve) => {
      if (this.pendingBatch && this.pendingBatch.kind !== 'has') {
        this.sealPendingBatch();
      }
      let batch = this.pendingBatch as PendingHasBatch | null;
      if (!batch) {
        batch = { kind: 'has', entries: new Map() };
        this.pendingBatch = batch;
        this.scheduleBatchFlush(batch);
      }
      let waiters = batch.entries.get(hashHex);
      if (!waiters) {
        waiters = [];
        batch.entries.set(hashHex, waiters);
      }
      waiters.push(resolve);
    });
  }

  hasMany(hashes: readonly Hash[]): Promise<boolean[]> {
    if (hashes.length === 0) return Promise.resolve([]);
    return this.hasManyHex(hashes.map((hash) => toHex(hash)));
  }

  async hasManyHex(hashHexes: readonly string[]): Promise<boolean[]> {
    if (hashHexes.length === 0) return [];
    this.sealPendingBatch();
    const out = new Array<boolean>(hashHexes.length).fill(false);
    try {
      await this.runWithBackend((idb) =>
        idbHasMany(idb, hashHexes, (index, exists) => {
          out[index] = exists;
        }),
      );
      return out;
    } catch (e) {
      console.error('[DexieStore] has error:', e);
      return out.fill(false);
    }
  }

  sizeOf(hash: Hash): Promise<number | null> {
    if (!hash) return Promise.resolve(null);
    return this.sizeOfHex(toHex(hash));
  }

  sizeOfHex(hashHex: string): Promise<number | null> {
    if (!hashHex) return Promise.resolve(null);
    return new Promise<number | null>((resolve) => {
      if (this.pendingBatch && this.pendingBatch.kind !== 'sizeOf') {
        this.sealPendingBatch();
      }
      let batch = this.pendingBatch as PendingSizeOfBatch | null;
      if (!batch) {
        batch = { kind: 'sizeOf', entries: new Map() };
        this.pendingBatch = batch;
        this.scheduleBatchFlush(batch);
      }
      let waiters = batch.entries.get(hashHex);
      if (!waiters) {
        waiters = [];
        batch.entries.set(hashHex, waiters);
      }
      waiters.push(resolve);
    });
  }

  delete(hash: Hash): Promise<boolean> {
    if (!hash) return Promise.resolve(false);
    return this.deleteByHex(toHex(hash));
  }

  deleteByHex(hashHex: string): Promise<boolean> {
    if (!hashHex) return Promise.resolve(false);
    return new Promise<boolean>((resolve) => {
      if (this.pendingBatch && this.pendingBatch.kind !== 'delete') {
        this.sealPendingBatch();
      }
      let batch = this.pendingBatch as PendingDeleteBatch | null;
      if (!batch) {
        batch = { kind: 'delete', entries: new Map() };
        this.pendingBatch = batch;
        this.scheduleBatchFlush(batch);
      }
      let waiters = batch.entries.get(hashHex);
      if (!waiters) {
        waiters = [];
        batch.entries.set(hashHex, waiters);
      }
      waiters.push(resolve);
    });
  }

  /**
   * Get all stored hashes
   */
  async keys(): Promise<Hash[]> {
    this.sealPendingBatch();
    try {
      const hashHexes = await this.runWithBackend(idbAllKeys);
      const out = new Array<Hash>(hashHexes.length);
      for (let i = 0; i < hashHexes.length; i++) {
        out[i] = fromHex(hashHexes[i]!);
      }
      return out;
    } catch (e) {
      console.error('[DexieStore] keys error:', e);
      return [];
    }
  }

  /**
   * Clear all data
   */
  async clear(): Promise<void> {
    this.sealPendingBatch();
    // Pending touches become obsolete once cleared; any already-dispatched flush
    // transaction on `accesses` is serialized ahead of `idbClearAll` by IDB.
    this.drainPendingTouches();
    try {
      await this.runWithBackend(idbClearAll);
    } catch (e) {
      console.error('[DexieStore] clear error:', e);
    }
  }

  /**
   * Get both stored item count and total payload bytes in one O(1) lookup.
   */
  async getStats(): Promise<StoreStats> {
    this.sealPendingBatch();
    try {
      return await this.runWithBackend(idbReadStats);
    } catch (e) {
      console.error('[DexieStore] stats error:', e);
      return { count: 0, bytes: 0 };
    }
  }

  /**
   * Get count of stored items (O(1) via transactional stats).
   */
  async count(): Promise<number> {
    this.sealPendingBatch();
    try {
      return (await this.runWithBackend(idbReadStats)).count;
    } catch (e) {
      console.error('[DexieStore] count error:', e);
      return 0;
    }
  }

  /** Total payload bytes, maintained in the same transaction as every blob mutation. */
  async totalBytes(): Promise<number> {
    this.sealPendingBatch();
    try {
      return (await this.runWithBackend(idbReadStats)).bytes;
    } catch (e) {
      console.error('[DexieStore] totalBytes error:', e);
      return 0;
    }
  }

  /**
   * Evict least-recently-used entries until totalBytes is below maxBytes.
   * Returns the number of entries deleted.
   */
  async evict(
    maxBytes: number,
    protectedHashes: ReadonlySet<string> = new Set(),
    options?: EvictOptions,
  ): Promise<number> {
    this.sealPendingBatch();
    const run = this.pendingEviction.then(() => this.evictBatches(maxBytes, protectedHashes, options));
    this.pendingEviction = run.catch(() => undefined);
    return run;
  }

  private async evictBatches(
    maxBytes: number,
    protectedHashes: ReadonlySet<string>,
    options?: EvictOptions,
  ): Promise<number> {
    this.sealPendingBatch();
    let drainedTouches: PendingTouch[] = [];
    try {
      const initial = await this.runWithBackend(idbReadStats);
      if (initial.bytes <= maxBytes) {
        return 0;
      }
      const idb = await this.ensureBackend();

      if (this.lastAccessFlushPromise) {
        await this.lastAccessFlushPromise;
      }
      drainedTouches = this.drainPendingTouches();

      let after: [number, string] | undefined;
      let bytesRemoved = 0;
      let entriesRemoved = 0;
      const onEvicted = options?.onEvicted;

      for (;;) {
        const batchTouches = drainedTouches;
        drainedTouches = [];
        let result;
        try {
          result = await idbEvictBatch(idb, maxBytes, protectedHashes, after, batchTouches);
        } catch (err) {
          this.restorePendingTouches(batchTouches);
          throw err;
        }
        after = result.after;
        if (result.evictedKeys.length > 0) {
          bytesRemoved += result.bytesRemoved;
          entriesRemoved += result.evictedKeys.length;
          onEvicted?.(result.evictedKeys);
        }
        if (result.finished) break;
      }

      if (!entriesRemoved) return 0;
      console.log(`[DexieStore] Evicted ${entriesRemoved} entries (${bytesRemoved} bytes)`);
      return entriesRemoved;
    } catch (e) {
      this.restorePendingTouches(drainedTouches);
      console.error('[DexieStore] evict error:', e);
      return 0;
    }
  }

  /**
   * Close the database connection
   */
  close(): void {
    this.closed = true;
    this.readyBackend = null;
    this.openPromise = null;
    if (this.lastAccessFlushTimer !== null) {
      clearTimeout(this.lastAccessFlushTimer);
      this.lastAccessFlushTimer = null;
    }
    this.pendingLastAccessUpdates.clear();
    const pending = this.pendingBatch;
    this.pendingBatch = null;
    if (pending) {
      switch (pending.kind) {
        case 'get':
        case 'sizeOf':
          for (const waiters of pending.entries.values()) {
            for (const resolve of waiters) resolve(null);
          }
          break;
        case 'has':
        case 'delete':
          for (const waiters of pending.entries.values()) {
            for (const resolve of waiters) resolve(false);
          }
          break;
        case 'put':
          for (const resolve of pending.waiters) resolve(false);
          break;
      }
    }
    this.db.close();
  }

  /**
   * Delete the entire database
   */
  static async deleteDatabase(dbName: string = 'hashtree'): Promise<void> {
    await Dexie.delete(dbName);
  }
}
