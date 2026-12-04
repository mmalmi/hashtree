import { BlossomStore, fromHex, } from '@hashtree/core';
import { finalizeEvent, generateSecretKey } from 'nostr-tools/pure';
import { BlossomBandwidthTracker, } from './blossomBandwidthTracker.js';
import { InFlightReads, copyBlobBytes } from '../inFlightReads.js';
export const DEFAULT_BLOSSOM_SERVERS = [];
const MAX_CONCURRENT_READ_FETCHES = 32;
const MAX_CONCURRENT_HEAD_FETCHES = 64;
const DEFAULT_FETCH_TIMEOUT_MS = 6_000;
let activeReadFetches = 0;
const pendingReadFetchWaiters = [];
let activeHeadFetches = 0;
const pendingHeadFetchWaiters = [];
function normalizeServerUrl(url) {
    return url.replace(/\/+$/, '');
}
function normalizeServers(servers) {
    const source = servers && servers.length > 0 ? servers : DEFAULT_BLOSSOM_SERVERS;
    const unique = new Map();
    for (const server of source) {
        const url = normalizeServerUrl(server.url.trim());
        if (!url)
            continue;
        unique.set(url, {
            url,
            read: server.read ?? true,
            write: server.write ?? false,
            ...(server.preferBatchReads === true ? { preferBatchReads: true } : {}),
        });
    }
    return Array.from(unique.values());
}
function createEphemeralSigner() {
    const secretKey = generateSecretKey();
    return async (template) => {
        const event = finalizeEvent({
            ...template,
            kind: template.kind,
            created_at: template.created_at,
            content: template.content,
            tags: template.tags,
        }, secretKey);
        return {
            kind: event.kind,
            created_at: event.created_at,
            content: event.content,
            tags: event.tags,
            pubkey: event.pubkey,
            id: event.id,
            sig: event.sig,
        };
    };
}
function releaseReadFetchSlot() {
    activeReadFetches = Math.max(0, activeReadFetches - 1);
    pendingReadFetchWaiters.shift()?.();
}
function withReadFetchSlot(loader) {
    return new Promise((resolve, reject) => {
        const start = () => {
            activeReadFetches += 1;
            let pending;
            try {
                pending = loader();
            }
            catch (error) {
                releaseReadFetchSlot();
                reject(error);
                return;
            }
            pending
                .then(resolve, reject)
                .finally(() => {
                releaseReadFetchSlot();
            });
        };
        if (activeReadFetches < MAX_CONCURRENT_READ_FETCHES) {
            start();
            return;
        }
        pendingReadFetchWaiters.push(start);
    });
}
function withHeadFetchSlot(loader) {
    return new Promise((resolve, reject) => {
        const start = () => {
            activeHeadFetches += 1;
            Promise.resolve()
                .then(loader)
                .then(resolve, reject)
                .finally(() => {
                activeHeadFetches = Math.max(0, activeHeadFetches - 1);
                pendingHeadFetchWaiters.shift()?.();
            });
        };
        if (activeHeadFetches < MAX_CONCURRENT_HEAD_FETCHES) {
            start();
            return;
        }
        pendingHeadFetchWaiters.push(start);
    });
}
export class BlossomTransport {
    servers;
    signer;
    bandwidthTracker;
    inflightFetches = new InFlightReads(copyBlobBytes);
    fetchTimeoutMs;
    store;
    constructor(servers, onBandwidthUpdate, fetchTimeoutMs = DEFAULT_FETCH_TIMEOUT_MS) {
        this.servers = normalizeServers(servers);
        this.signer = createEphemeralSigner();
        this.bandwidthTracker = new BlossomBandwidthTracker(onBandwidthUpdate);
        this.fetchTimeoutMs = fetchTimeoutMs;
        this.store = this.createStore(this.servers);
    }
    setServers(servers) {
        this.servers = normalizeServers(servers);
        this.store = this.createStore(this.servers);
    }
    getServers() {
        return this.servers;
    }
    getReadServers() {
        return this.servers.filter((server) => server.read !== false);
    }
    getWriteServers() {
        return this.servers.filter(server => !!server.write);
    }
    getBandwidthStats() {
        return this.bandwidthTracker.getStats();
    }
    createStore(servers, onUploadProgress) {
        return new BlossomStore({
            servers,
            signer: this.signer,
            onUploadProgress,
            logger: (entry) => {
                this.bandwidthTracker.apply(entry);
            },
        });
    }
    createUploadStore(onUploadProgress) {
        return this.createStore(this.servers, onUploadProgress);
    }
    async upload(hashHex, data, _mimeType, onUploadProgress) {
        if (!this.servers.some(server => server.write))
            return;
        const uploadMimeType = 'application/octet-stream';
        if (onUploadProgress) {
            const store = this.createStore(this.servers, onUploadProgress);
            await store.put(fromHex(hashHex), data, uploadMimeType);
            return;
        }
        await this.store.put(fromHex(hashHex), data, uploadMimeType);
    }
    fetch(hashHex) {
        return this.inflightFetches.read(hashHex, () => this.fetchInternal(() => this.store.get(fromHex(hashHex))));
    }
    async fetchFromServer(hashHex, serverUrl) {
        const normalizedServerUrl = normalizeServerUrl(serverUrl.trim());
        if (!normalizedServerUrl) {
            return null;
        }
        return await this.inflightFetches.read(`${normalizedServerUrl}::${hashHex}`, () => this.fetchInternal(() => this.store.getFromServers(fromHex(hashHex), [normalizedServerUrl])));
    }
    async stat(hashHex) {
        if (!/^[0-9a-f]{64}$/i.test(hashHex)) {
            return null;
        }
        const normalizedHashHex = hashHex.toLowerCase();
        for (const server of this.getReadServers()) {
            try {
                const response = await withHeadFetchSlot(async () => await fetch(`${server.url}/${normalizedHashHex}.bin`, { method: 'HEAD', credentials: 'omit', signal: AbortSignal.timeout(this.fetchTimeoutMs) }));
                if (!response.ok) {
                    continue;
                }
                const contentLength = Number(response.headers.get('content-length'));
                return {
                    size: Number.isFinite(contentLength) && contentLength >= 0 ? contentLength : null,
                };
            }
            catch {
                continue;
            }
        }
        return null;
    }
    fetchInternal(loader) {
        return withReadFetchSlot(() => new Promise((resolve, reject) => {
            let settled = false;
            const timeoutId = setTimeout(() => {
                if (settled)
                    return;
                settled = true;
                reject(new Error(`Blossom read timed out after ${this.fetchTimeoutMs}ms`));
            }, this.fetchTimeoutMs);
            loader()
                .then((data) => {
                if (settled)
                    return;
                settled = true;
                clearTimeout(timeoutId);
                resolve(data);
            })
                .catch((error) => {
                if (settled)
                    return;
                settled = true;
                clearTimeout(timeoutId);
                reject(error);
            });
        }));
    }
}
//# sourceMappingURL=blossomTransport.js.map