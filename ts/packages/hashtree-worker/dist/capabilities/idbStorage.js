import { sha256, toHex } from '@hashtree/core';
import { DexieStore } from '@hashtree/dexie';
import Dexie from 'dexie';
const HASH_HEX_PATTERN = /^[0-9a-f]{64}$/;
function normalizeHashHex(hashHex) {
    const normalized = hashHex.toLowerCase();
    if (!HASH_HEX_PATTERN.test(normalized)) {
        throw new Error('Invalid blob hash');
    }
    return normalized;
}
function isCanonicalHashHex(value) {
    return typeof value === 'string' && HASH_HEX_PATTERN.test(value);
}
class PeerShareAuthorizationDB extends Dexie {
    authorizations;
    constructor(dbName) {
        super(`${dbName}-peer-share`, {
            chromeTransactionDurability: 'relaxed',
            cache: 'disabled',
        });
        this.version(1).stores({ authorizations: '&hashHex' });
    }
}
export class IdbBlobStorage {
    store;
    peerShare;
    onPeerShareRevoked;
    maxBytes;
    writesSinceEviction = 0;
    evictionPromise = null;
    static EVICTION_WRITE_INTERVAL = 32;
    constructor(dbName, maxBytes, onPeerShareRevoked = () => { }) {
        this.store = new DexieStore(dbName);
        this.peerShare = new PeerShareAuthorizationDB(dbName);
        this.onPeerShareRevoked = onPeerShareRevoked;
        this.maxBytes = maxBytes;
    }
    setMaxBytes(maxBytes) {
        this.maxBytes = maxBytes;
    }
    getMaxBytes() {
        return this.maxBytes;
    }
    async put(data) {
        const hashHex = toHex(await sha256(data));
        await this.store.putByHex(hashHex, data);
        void this.scheduleEviction();
        return hashHex;
    }
    async putByHash(hashHex, data) {
        const computed = toHex(await sha256(data));
        if (computed !== hashHex) {
            throw new Error('Hash mismatch while caching fetched blob');
        }
        await this.store.putByHex(hashHex, data);
        void this.scheduleEviction();
    }
    async putByHashTrusted(hashHex, data) {
        await this.store.putByHex(hashHex, data);
        void this.scheduleEviction();
    }
    async putManyByHashTrusted(entries) {
        if (entries.length === 0)
            return;
        await this.store.putManyByHex(entries);
        void this.scheduleEviction(entries.length);
    }
    async get(hashHex) {
        return this.store.getByHex(hashHex);
    }
    async has(hashHex) {
        return this.store.hasByHex(hashHex);
    }
    async sizeOf(hashHex) {
        return this.store.sizeOfHex(hashHex);
    }
    async delete(hashHex) {
        const normalized = normalizeHashHex(hashHex);
        const deleted = await this.store.deleteByHex(normalized);
        await this.revokePeerSharing([normalized]);
        return deleted;
    }
    async authorizePeerSharing(hashHexes) {
        const authorizations = [...new Set(Array.from(hashHexes, normalizeHashHex))].map((hashHex) => ({ hashHex }));
        if (authorizations.length > 0) {
            await this.peerShare.authorizations.bulkPut(authorizations);
        }
    }
    async loadPeerShareAuthorizations() {
        const storedKeys = await this.peerShare.authorizations.toCollection().primaryKeys();
        const hashHexes = storedKeys.filter(isCanonicalHashHex);
        const malformedKeys = storedKeys.filter((hashHex) => !isCanonicalHashHex(hashHex));
        if (malformedKeys.length > 0) {
            await this.peerShare.authorizations.bulkDelete(malformedKeys);
        }
        if (hashHexes.length === 0) {
            return [];
        }
        const presentFlags = await this.store.hasManyHex(hashHexes);
        const present = [];
        const stale = [];
        for (let i = 0; i < hashHexes.length; i += 1) {
            const hashHex = hashHexes[i];
            if (presentFlags[i]) {
                present.push(hashHex);
            }
            else {
                stale.push(hashHex);
            }
        }
        await this.revokePeerSharing(stale);
        return present;
    }
    async getStats() {
        const { count: items, bytes } = await this.store.getStats();
        return { items, bytes, maxBytes: this.maxBytes };
    }
    close() {
        this.store.close();
        this.peerShare.close();
    }
    async revokePeerSharing(hashHexes) {
        if (hashHexes.length === 0)
            return;
        await this.peerShare.authorizations.bulkDelete([...hashHexes]);
        this.onPeerShareRevoked(hashHexes);
    }
    scheduleEviction(writeCount = 1) {
        this.writesSinceEviction += writeCount;
        if (this.writesSinceEviction < IdbBlobStorage.EVICTION_WRITE_INTERVAL) {
            return;
        }
        this.writesSinceEviction = 0;
        if (this.evictionPromise) {
            return;
        }
        const evictedHashes = [];
        this.evictionPromise = this.store
            .evict(this.maxBytes, undefined, {
            onEvicted: (batch) => {
                for (let i = 0; i < batch.length; i += 1) {
                    evictedHashes.push(batch[i]);
                }
            },
        })
            .then(async (evictedCount) => {
            if (evictedCount > 0 && evictedHashes.length > 0) {
                const matches = await this.peerShare.authorizations.bulkGet(evictedHashes);
                const authorizedEvicted = [];
                for (let i = 0; i < evictedHashes.length; i += 1) {
                    if (matches[i]) {
                        authorizedEvicted.push(evictedHashes[i]);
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
//# sourceMappingURL=idbStorage.js.map