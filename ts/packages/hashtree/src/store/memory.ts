/**
 * In-memory content-addressed store
 * Useful for testing and temporary data
 */

import { Store, Hash, toHex, fromHex } from '../types.js';

export interface MemoryStoreOptions {
  /** Return a defensive copy on get/watch (default: true). */
  copyOnRead?: boolean;
  /** Store a defensive copy on put (default: true). */
  copyOnWrite?: boolean;
}

export class MemoryStore implements Store {
  private data = new Map<string, Uint8Array>();
  private watchers = new Map<string, Set<(data: Uint8Array) => void>>();
  private byteCount = 0;
  private readonly copyOnRead: boolean;
  private readonly copyOnWrite: boolean;

  constructor(options?: MemoryStoreOptions) {
    this.copyOnRead = options?.copyOnRead ?? true;
    this.copyOnWrite = options?.copyOnWrite ?? true;
  }

  private putSync(hash: Hash, data: Uint8Array): boolean {
    const key = toHex(hash);
    if (this.data.has(key)) {
      return false;
    }
    const stored = this.copyOnWrite ? new Uint8Array(data) : data;
    this.data.set(key, stored);
    this.byteCount += stored.byteLength;
    const subs = this.watchers.get(key);
    if (subs) {
      this.watchers.delete(key);
      for (const cb of subs) {
        try {
          cb(this.copyOnRead ? new Uint8Array(stored) : stored);
        } catch {
          // Subscriber errors must not affect put
        }
      }
    }
    return true;
  }

  private getSync(hash: Hash): Uint8Array | null {
    const data = this.data.get(toHex(hash));
    if (!data) return null;
    return this.copyOnRead ? new Uint8Array(data) : data;
  }

  async put(hash: Hash, data: Uint8Array): Promise<boolean> {
    return this.putSync(hash, data);
  }

  async get(hash: Hash): Promise<Uint8Array | null> {
    return this.getSync(hash);
  }

  async has(hash: Hash): Promise<boolean> {
    return this.data.has(toHex(hash));
  }

  async getMany(hashes: readonly Hash[]): Promise<Array<Uint8Array | null>> {
    const out = new Array<Uint8Array | null>(hashes.length);
    for (let i = 0; i < hashes.length; i += 1) {
      out[i] = this.getSync(hashes[i]!);
    }
    return out;
  }

  async putMany(entries: ReadonlyArray<{ hash: Hash; data: Uint8Array }>): Promise<boolean[]> {
    const out = new Array<boolean>(entries.length);
    for (let i = 0; i < entries.length; i += 1) {
      const entry = entries[i]!;
      out[i] = this.putSync(entry.hash, entry.data);
    }
    return out;
  }

  async hasMany(hashes: readonly Hash[]): Promise<boolean[]> {
    const out = new Array<boolean>(hashes.length);
    for (let i = 0; i < hashes.length; i += 1) {
      out[i] = this.data.has(toHex(hashes[i]!));
    }
    return out;
  }

  async delete(hash: Hash): Promise<boolean> {
    const key = toHex(hash);
    const existing = this.data.get(key);
    if (!existing) {
      return false;
    }
    this.data.delete(key);
    this.byteCount -= existing.byteLength;
    return true;
  }

  watch(hash: Hash, callback: (data: Uint8Array) => void): () => void {
    const key = toHex(hash);
    const existing = this.data.get(key);
    if (existing) {
      callback(this.copyOnRead ? new Uint8Array(existing) : existing);
      return () => {};
    }
    let subs = this.watchers.get(key);
    if (!subs) {
      subs = new Set();
      this.watchers.set(key, subs);
    }
    subs.add(callback);
    return () => {
      const current = this.watchers.get(key);
      if (!current) return;
      current.delete(callback);
      if (current.size === 0) this.watchers.delete(key);
    };
  }

  /**
   * Get number of stored items
   */
  get size(): number {
    return this.data.size;
  }

  /**
   * Get total bytes stored
   */
  get totalBytes(): number {
    return this.byteCount;
  }

  /**
   * Clear all data
   */
  clear(): void {
    this.data.clear();
    this.byteCount = 0;
  }

  /**
   * List all hashes
   */
  keys(): Hash[] {
    const out = new Array<Hash>(this.data.size);
    let i = 0;
    for (const hex of this.data.keys()) {
      out[i++] = fromHex(hex);
    }
    return out;
  }
}
