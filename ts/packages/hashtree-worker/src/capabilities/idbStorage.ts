import { sha256, toHex } from '@hashtree/core';
import { DexieStore } from '@hashtree/dexie';
import Dexie, { type Table } from 'dexie';

export interface StorageStats {
  items: number;
  bytes: number;
  maxBytes: number;
}

interface PeerShareAuthorization {
  hashHex: string;
}

type PeerShareRevocationHandler = (hashHexes: readonly string[]) => void;

const HASH_HEX_PATTERN = /^[0-9a-f]{64}$/;

function normalizeHashHex(hashHex: string): string {
  const normalized = hashHex.toLowerCase();
  if (!HASH_HEX_PATTERN.test(normalized)) {
    throw new Error('Invalid blob hash');
  }
  return normalized;
}

function isCanonicalHashHex(value: unknown): value is string {
  return typeof value === 'string' && HASH_HEX_PATTERN.test(value);
}

class PeerShareAuthorizationDB extends Dexie {
  authorizations!: Table<PeerShareAuthorization, string>;

  constructor(dbName: string) {
    super(`${dbName}-peer-share`, {
      chromeTransactionDurability: 'relaxed',
      cache: 'disabled',
    });
    this.version(1).stores({ authorizations: '&hashHex' });
  }
}

export class IdbBlobStorage {
  private readonly store: DexieStore;
  private readonly peerShare: PeerShareAuthorizationDB;
  private readonly onPeerShareRevoked: PeerShareRevocationHandler;
  private maxBytes: number;
  private writesSinceEviction = 0;
  private evictionPromise: Promise<void> | null = null;

  private static readonly EVICTION_WRITE_INTERVAL = 32;

  constructor(
    dbName: string,
    maxBytes: number,
    onPeerShareRevoked: PeerShareRevocationHandler = () => {},
  ) {
    this.store = new DexieStore(dbName);
    this.peerShare = new PeerShareAuthorizationDB(dbName);
    this.onPeerShareRevoked = onPeerShareRevoked;
    this.maxBytes = maxBytes;
  }

  setMaxBytes(maxBytes: number): void {
    this.maxBytes = maxBytes;
  }

  getMaxBytes(): number {
    return this.maxBytes;
  }

  async put(data: Uint8Array): Promise<string> {
    const hashHex = toHex(await sha256(data));
    await this.store.putByHex(hashHex, data);
    void this.scheduleEviction();
    return hashHex;
  }

  async putByHash(hashHex: string, data: Uint8Array): Promise<void> {
    const computed = toHex(await sha256(data));
    if (computed !== hashHex) {
      throw new Error('Hash mismatch while caching fetched blob');
    }
    await this.store.putByHex(hashHex, data);
    void this.scheduleEviction();
  }

  async putByHashTrusted(hashHex: string, data: Uint8Array): Promise<void> {
    await this.store.putByHex(hashHex, data);
    void this.scheduleEviction();
  }

  async putManyByHashTrusted(entries: ReadonlyArray<{ hashHex: string; data: Uint8Array }>): Promise<void> {
    if (entries.length === 0) return;
    await this.store.putManyByHex(entries);
    void this.scheduleEviction(entries.length);
  }

  async get(hashHex: string): Promise<Uint8Array | null> {
    return this.store.getByHex(hashHex);
  }

  async has(hashHex: string): Promise<boolean> {
    return this.store.hasByHex(hashHex);
  }

  async sizeOf(hashHex: string): Promise<number | null> {
    return this.store.sizeOfHex(hashHex);
  }

  async delete(hashHex: string): Promise<boolean> {
    const normalized = normalizeHashHex(hashHex);
    const deleted = await this.store.deleteByHex(normalized);
    await this.revokePeerSharing([normalized]);
    return deleted;
  }

  async authorizePeerSharing(hashHexes: Iterable<string>): Promise<void> {
    const authorizations = [...new Set(
      Array.from(hashHexes, normalizeHashHex),
    )].map((hashHex) => ({ hashHex }));
    if (authorizations.length > 0) {
      await this.peerShare.authorizations.bulkPut(authorizations);
    }
  }

  async loadPeerShareAuthorizations(): Promise<string[]> {
    const storedKeys: unknown[] = await this.peerShare.authorizations.toCollection().primaryKeys();
    const hashHexes = storedKeys.filter(isCanonicalHashHex);
    const malformedKeys = storedKeys.filter((hashHex) => !isCanonicalHashHex(hashHex));
    if (malformedKeys.length > 0) {
      await this.peerShare.authorizations.bulkDelete(malformedKeys as string[]);
    }
    if (hashHexes.length === 0) {
      return [];
    }

    const presentFlags = await this.store.hasManyHex(hashHexes);
    const present: string[] = [];
    const stale: string[] = [];
    for (let i = 0; i < hashHexes.length; i += 1) {
      const hashHex = hashHexes[i]!;
      if (presentFlags[i]) {
        present.push(hashHex);
      } else {
        stale.push(hashHex);
      }
    }
    await this.revokePeerSharing(stale);
    return present;
  }

  async getStats(): Promise<StorageStats> {
    const { count: items, bytes } = await this.store.getStats();
    return { items, bytes, maxBytes: this.maxBytes };
  }

  close(): void {
    this.store.close();
    this.peerShare.close();
  }

  private async revokePeerSharing(hashHexes: readonly string[]): Promise<void> {
    if (hashHexes.length === 0) return;
    await this.peerShare.authorizations.bulkDelete([...hashHexes]);
    this.onPeerShareRevoked(hashHexes);
  }

  private scheduleEviction(writeCount = 1): void {
    this.writesSinceEviction += writeCount;
    if (this.writesSinceEviction < IdbBlobStorage.EVICTION_WRITE_INTERVAL) {
      return;
    }
    this.writesSinceEviction = 0;

    if (this.evictionPromise) {
      return;
    }

    const evictedHashes: string[] = [];
    this.evictionPromise = this.store
      .evict(this.maxBytes, undefined, {
        onEvicted: (batch) => {
          for (let i = 0; i < batch.length; i += 1) {
            evictedHashes.push(batch[i]!);
          }
        },
      })
      .then(async (evictedCount) => {
        if (evictedCount > 0 && evictedHashes.length > 0) {
          const matches = await this.peerShare.authorizations.bulkGet(evictedHashes);
          const authorizedEvicted: string[] = [];
          for (let i = 0; i < evictedHashes.length; i += 1) {
            if (matches[i]) {
              authorizedEvicted.push(evictedHashes[i]!);
            }
          }
          await this.revokePeerSharing(authorizedEvicted);
        }
      })
      .finally(() => {
        this.evictionPromise = null;
      });
  }
}
