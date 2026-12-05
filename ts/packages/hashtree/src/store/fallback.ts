/**
 * FallbackStore - Store with cascading fallback sources
 *
 * Tries stores in order until data is found.
 * Caches successful remote fetches to primary store.
 *
 * Example: local (Dexie) -> FIPS mesh -> Blossom
 */

import { toHex, type Store, type Hash } from '../types.js';
import { verifyBlobData } from '../blob-route.js';

/** Minimal interface for read-only fallback sources */
export interface ReadableStore {
  get(hash: Hash, signal?: AbortSignal): Promise<Uint8Array | null>;
}

/** Minimal interface for writable stores (optional put for fire-and-forget writes) */
export interface WritableStore extends ReadableStore {
  put?(hash: Hash, data: Uint8Array): Promise<boolean>;
}

export interface FallbackStoreConfig {
  /** Primary local store (reads/writes) */
  primary: Store;
  /** Fallback stores to try in order (read-only, writes are fire-and-forget) */
  fallbacks: WritableStore[];
  /** Timeout for fallback stores (ms) */
  timeout?: number;
}

interface InFlightFallbackRead {
  waiters: number;
  promise: Promise<Uint8Array | null>;
}

export class FallbackStore implements Store {
  private primary: Store;
  private fallbacks: WritableStore[];
  private timeout: number;
  private inflightReads = new Map<string, InFlightFallbackRead>();
  readonly watch?: (hash: Hash, callback: (data: Uint8Array) => void) => () => void;

  constructor(config: FallbackStoreConfig) {
    this.primary = config.primary;
    this.fallbacks = config.fallbacks;
    this.timeout = config.timeout ?? 5000;
    if (typeof config.primary.watch === 'function') {
      const primaryWatch = config.primary.watch.bind(config.primary);
      this.watch = (hash, callback) => primaryWatch(hash, callback);
    }
  }

  async put(hash: Hash, data: Uint8Array): Promise<boolean> {
    // Write to primary
    const success = await this.primary.put(hash, data);

    // Fire-and-forget writes to fallback stores (if they support put)
    for (const store of this.fallbacks) {
      if (store.put) {
        store.put(hash, data).catch(() => {
          // Silently ignore - fallbacks are best-effort
        });
      }
    }

    return success;
  }

  async get(hash: Hash): Promise<Uint8Array | null> {
    // Try primary first
    const primaryData = await this.primary.get(hash);
    if (primaryData) return primaryData;

    if (this.fallbacks.length === 0) {
      return null;
    }

    const key = toHex(hash);
    let entry = this.inflightReads.get(key);
    if (!entry) {
      const created: InFlightFallbackRead = {
        waiters: 1,
        promise: Promise.resolve(null),
      };
      created.promise = (async () => {
        try {
          return await this.loadFromFallbacks(hash, key);
        } finally {
          if (this.inflightReads.get(key) === created) {
            this.inflightReads.delete(key);
          }
        }
      })();
      this.inflightReads.set(key, created);
      entry = created;
    } else {
      entry.waiters += 1;
    }

    const data = await entry.promise;
    if (!data) return null;
    // Isolate copies when multiple callers coalesce onto the same fallback read.
    return entry.waiters > 1 ? new Uint8Array(data) : data;
  }

  async has(hash: Hash): Promise<boolean> {
    return this.primary.has(hash);
  }

  async delete(hash: Hash): Promise<boolean> {
    return this.primary.delete(hash);
  }

  /** Add a fallback store dynamically */
  addFallback(store: WritableStore): void {
    this.fallbacks.push(store);
  }

  /** Remove a fallback store */
  removeFallback(store: WritableStore): void {
    const idx = this.fallbacks.indexOf(store);
    if (idx >= 0) this.fallbacks.splice(idx, 1);
  }

  private loadFromFallbacks(hash: Hash, hashHex: string): Promise<Uint8Array | null> {
    const fallbacks = this.fallbacks;
    const controller = new AbortController();
    let won = false;

    return new Promise<Uint8Array | null>((resolve) => {
      let settled = false;
      let remaining = fallbacks.length;

      const finish = (result: Uint8Array | null) => {
        if (settled) return;
        settled = true;
        clearTimeout(timeoutId);
        resolve(result);
      };

      const timeoutId = setTimeout(() => {
        // Resolve the caller with null on timeout while leaving in-flight
        // fallbacks uncancelled so late valid responses still populate primary.
        finish(null);
      }, this.timeout);

      for (const store of fallbacks) {
        let getPromise: Promise<Uint8Array | null>;
        try {
          getPromise = store.get(hash, controller.signal);
        } catch {
          getPromise = Promise.resolve(null);
        }

        getPromise
          .then(async (lateData) => {
            if (!lateData || won) return null;
            const verifiedData = await verifyBlobData(hash, lateData, 'fallback', hashHex);
            if (won) return null;
            won = true;
            controller.abort();
            this.primary.put(hash, verifiedData).catch(() => {
              // Ignore cache errors for late data
            });
            return verifiedData;
          })
          .catch(() => null)
          .then((result) => {
            if (settled) return;
            if (result) {
              finish(result);
              return;
            }
            remaining -= 1;
            if (remaining === 0) {
              finish(null);
            }
          });
      }
    });
  }
}
