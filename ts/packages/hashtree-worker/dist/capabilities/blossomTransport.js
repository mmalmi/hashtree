import { BlossomStore, fromHex, } from '@hashtree/core';
import { finalizeEvent, generateSecretKey } from 'nostr-tools/pure';
import { BlossomBandwidthTracker, } from './blossomBandwidthTracker.js';
import { copyBlobBytes } from '../inFlightReads.js';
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
    while (pendingReadFetchWaiters.length > 0) {
        const next = pendingReadFetchWaiters.shift();
        if (!next.cancelled) {
            next.start();
            return;
        }
    }
}
function abortError(signal) {
    return signal?.reason instanceof Error
        ? signal.reason
        : new DOMException('Blossom read aborted', 'AbortError');
}
function withReadFetchSlot(loader, signal) {
    if (signal?.aborted) {
        return Promise.reject(abortError(signal));
    }
    return new Promise((resolve, reject) => {
        let entry = null;
        const onAbortWhileQueued = () => {
            if (entry && !entry.cancelled) {
                entry.cancelled = true;
                reject(abortError(signal));
            }
        };
        const start = () => {
            signal?.removeEventListener('abort', onAbortWhileQueued);
            if (signal?.aborted) {
                reject(abortError(signal));
                return;
            }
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
        entry = { start, cancelled: false };
        pendingReadFetchWaiters.push(entry);
        signal?.addEventListener('abort', onAbortWhileQueued, { once: true });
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
    inflightFetches = new Map();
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
            getTimeoutMs: this.fetchTimeoutMs,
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
    fetch(hashHex, signal) {
        return this.readShared(hashHex, (sharedSignal) => this.fetchInternal((s) => this.store.get(fromHex(hashHex), s), sharedSignal), signal);
    }
    async fetchFromServer(hashHex, serverUrl, signal) {
        const normalizedServerUrl = normalizeServerUrl(serverUrl.trim());
        if (!normalizedServerUrl) {
            return null;
        }
        return await this.readShared(`${normalizedServerUrl}::${hashHex}`, (sharedSignal) => this.fetchInternal((s) => this.store.getFromServers(fromHex(hashHex), [normalizedServerUrl], s), sharedSignal), signal);
    }
    async stat(hashHex) {
        if (!/^[0-9a-f]{64}$/i.test(hashHex)) {
            return null;
        }
        const normalizedHashHex = hashHex.toLowerCase();
        for (const server of this.getReadServers()) {
            if (this.store.isReadServerInBackoff(server.url)) {
                continue;
            }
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
    readShared(key, load, callerSignal) {
        if (callerSignal?.aborted) {
            return Promise.reject(abortError(callerSignal));
        }
        return new Promise((resolve, reject) => {
            let entry = this.inflightFetches.get(key);
            let isStarter = false;
            if (!entry) {
                entry = {
                    controller: new AbortController(),
                    waiters: new Set(),
                };
                this.inflightFetches.set(key, entry);
                isStarter = true;
            }
            const target = entry;
            const waiter = {
                resolve,
                reject,
                cleanup: () => {
                    callerSignal?.removeEventListener('abort', onCallerAbort);
                },
            };
            const onCallerAbort = () => {
                if (!target.waiters.delete(waiter))
                    return;
                waiter.cleanup();
                if (target.waiters.size === 0) {
                    if (this.inflightFetches.get(key) === target) {
                        this.inflightFetches.delete(key);
                    }
                    if (!target.controller.signal.aborted) {
                        target.controller.abort(abortError(callerSignal));
                    }
                }
                reject(abortError(callerSignal));
            };
            target.waiters.add(waiter);
            callerSignal?.addEventListener('abort', onCallerAbort, { once: true });
            if (!isStarter)
                return;
            let pending;
            try {
                pending = load(target.controller.signal);
            }
            catch (error) {
                pending = Promise.reject(error);
            }
            pending.then((value) => {
                if (this.inflightFetches.get(key) === target) {
                    this.inflightFetches.delete(key);
                }
                const waiters = [...target.waiters];
                target.waiters.clear();
                waiters.forEach((w, index) => {
                    w.cleanup();
                    try {
                        w.resolve(index === 0 ? value : copyBlobBytes(value));
                    }
                    catch (error) {
                        w.reject(error);
                    }
                });
            }, (error) => {
                if (this.inflightFetches.get(key) === target) {
                    this.inflightFetches.delete(key);
                }
                const waiters = [...target.waiters];
                target.waiters.clear();
                for (const w of waiters) {
                    w.cleanup();
                    w.reject(error);
                }
            });
        });
    }
    fetchInternal(loader, callerSignal) {
        return withReadFetchSlot(() => new Promise((resolve, reject) => {
            if (callerSignal?.aborted) {
                reject(abortError(callerSignal));
                return;
            }
            let settled = false;
            const controller = new AbortController();
            const onCallerAbort = () => {
                if (!controller.signal.aborted) {
                    controller.abort(abortError(callerSignal));
                }
                if (settled)
                    return;
                settled = true;
                clearTimeout(timeoutId);
                reject(abortError(callerSignal));
            };
            callerSignal?.addEventListener('abort', onCallerAbort, { once: true });
            const timeoutId = setTimeout(() => {
                const timeoutError = new Error(`Blossom read timed out after ${this.fetchTimeoutMs}ms`);
                if (!controller.signal.aborted) {
                    controller.abort(timeoutError);
                }
                if (settled)
                    return;
                settled = true;
                callerSignal?.removeEventListener('abort', onCallerAbort);
                reject(timeoutError);
            }, this.fetchTimeoutMs);
            loader(controller.signal)
                .then((data) => {
                if (settled)
                    return;
                settled = true;
                clearTimeout(timeoutId);
                callerSignal?.removeEventListener('abort', onCallerAbort);
                resolve(data);
            })
                .catch((error) => {
                if (settled)
                    return;
                settled = true;
                clearTimeout(timeoutId);
                callerSignal?.removeEventListener('abort', onCallerAbort);
                reject(error);
            });
        }), callerSignal);
    }
}
//# sourceMappingURL=blossomTransport.js.map