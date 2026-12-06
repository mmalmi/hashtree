import Dexie, { type Table, type Transaction } from 'dexie';

export interface BlobEntry {
  hashHex: string;
  data: Uint8Array;
  /** Legacy v2/v3 field retained only on pre-v5 rows until overwritten. */
  lastAccess?: number;
}

export interface BlobAccessEntry {
  hashHex: string;
  size: number;
  lastAccess: number;
}

export interface StatsEntry {
  id: string;
  value: number;
  count?: number;
}

export const BLOB_BATCH_SIZE = 64;
export const ACCESS_ORDER_INDEX = '[lastAccess+hashHex]';

/**
 * Ensure a Uint8Array owns an exact-sized plain ArrayBuffer before writing to
 * or returning from IndexedDB. IndexedDB structured-clones the entire backing
 * ArrayBuffer of a TypedArray view, so unnormalized subviews cause severe
 * storage bloat and read/write amplification.
 */
export function normalizeBlobData(data: Uint8Array): Uint8Array {
  if (
    data.buffer instanceof ArrayBuffer
    && data.byteOffset === 0
    && data.byteLength === data.buffer.byteLength
  ) {
    return data;
  }
  const copy = new Uint8Array(data.byteLength);
  copy.set(data);
  return copy;
}

/** One bounded pass over legacy payloads. Preserve access times recorded since insertion. */
async function indexLegacySizes(tx: Transaction): Promise<void> {
  const blobs = tx.table<BlobEntry, string>('blobs');
  const accesses = tx.table<BlobAccessEntry, string>('accesses');
  let lastHash: string | undefined;
  let total = 0;
  let count = 0;
  while (true) {
    const page = await (lastHash === undefined ? blobs.orderBy(':id') : blobs.where(':id').above(lastHash))
      .limit(BLOB_BATCH_SIZE).toArray();
    if (!page.length) break;
    const previous = await accesses.bulkGet(page.map(blob => blob.hashHex));
    const now = Date.now();
    await accesses.bulkPut(page.map((blob, i) => {
      const size = blob.data.byteLength;
      total += size;
      count += 1;
      return {
        hashHex: blob.hashHex,
        size,
        lastAccess: previous[i]?.lastAccess ?? blob.lastAccess ?? now,
      };
    }));
    if (page.length < BLOB_BATCH_SIZE) break;
    lastHash = page[page.length - 1]!.hashHex;
  }
  await tx.table<StatsEntry, string>('stats').put({ id: 'bytes', value: total, count });
}

/** Backfill O(1) blob count into the existing stats row during v4 -> v5 upgrade. */
async function indexStatsCount(tx: Transaction): Promise<void> {
  const stats = tx.table<StatsEntry, string>('stats');
  const existing = await stats.get('bytes');
  if (typeof existing?.count === 'number') {
    return;
  }
  const count = await tx.table<BlobAccessEntry, string>('accesses').count();
  await stats.put({ id: 'bytes', value: existing?.value ?? 0, count });
}

export class HashTreeDB extends Dexie {
  blobs!: Table<BlobEntry, string>;
  accesses!: Table<BlobAccessEntry, string>;
  stats!: Table<StatsEntry, string>;

  constructor(dbName: string) {
    super(dbName, {
      chromeTransactionDurability: 'relaxed',
      cache: 'disabled',
    });

    // Version 1: Original schema without lastAccess
    this.version(1).stores({
      blobs: '&hashHex',
    });

    // Version 2: Add lastAccess field for LRU eviction
    this.version(2).stores({
      blobs: '&hashHex, lastAccess',
    }).upgrade(tx => {
      const now = Date.now();
      return tx.table('blobs').toCollection().modify(blob => {
        blob.lastAccess = now;
      });
    });

    // Version 3: Track access timestamps in a separate table so read hits
    // don't need to rewrite blob payload rows.
    this.version(3).stores({
      blobs: '&hashHex, lastAccess',
      accesses: '&hashHex, lastAccess',
    });

    // Version 4: Track per-blob size, compound LRU index, and transactional byte totals.
    this.version(4).stores({
      accesses: '&hashHex, lastAccess, [lastAccess+hashHex]',
      stats: '&id',
    }).upgrade(indexLegacySizes);

    // Version 5: Drop unused standalone lastAccess indexes on blobs and accesses,
    // and maintain O(1) item count alongside total bytes in stats.
    this.version(5).stores({
      blobs: '&hashHex',
      accesses: '&hashHex, [lastAccess+hashHex]',
      stats: '&id',
    }).upgrade(indexStatsCount);
  }
}

let supportsDurabilityOption = true;

export function openIdbTransaction(
  idb: IDBDatabase,
  storeNames: string | string[],
  mode: IDBTransactionMode,
): IDBTransaction {
  if (mode === 'readwrite' && supportsDurabilityOption) {
    try {
      return idb.transaction(storeNames, mode, { durability: 'relaxed' });
    } catch (err) {
      if (err instanceof TypeError || (err instanceof Error && err.name === 'TypeError')) {
        supportsDurabilityOption = false;
      } else {
        throw err;
      }
    }
  }
  return idb.transaction(storeNames, mode);
}
