import { fromHex } from '@hashtree/core';
import { TCP_BLOB_DEFAULT_HTL, TCP_BLOB_MAX_HTL, TCP_BLOB_SERVICE_PORT, TcpBlobTransport, } from './tcpBlobTransport.js';
export const HASHTREE_BLOB_CAPABILITY = 'hashtree.blob/1';
/**
 * Bridges a running FIPS node into HashtreeWorkerClient.setP2PProvider().
 * Provider selection uses supplied routes or a successful blob-service probe;
 * ordinary FIPS connections alone never qualify a peer as a file provider.
 */
export class FipsWorkerP2PProvider {
    options;
    transport;
    closed = false;
    probed = new Map();
    discovery = null;
    firstAvailableWaiters = new Set();
    discoveredHtl;
    constructor(options) {
        this.options = options;
        const discoveredHtl = options.discoveredHtl ?? 0;
        if (!Number.isInteger(discoveredHtl) || discoveredHtl < 0 || discoveredHtl > TCP_BLOB_MAX_HTL) {
            throw new Error('TCP/FIPS blob HTL is invalid');
        }
        this.discoveredHtl = discoveredHtl;
        this.transport = new TcpBlobTransport({
            endpoint: options.node,
            localStore: options.localStore,
            serveBlob: options.serveBlob,
            getUploadLimitBytesPerSecond: options.getUploadLimitBytesPerSecond,
            peerResourcePolicy: options.peerResourcePolicy,
            peerResourceBudget: options.peerResourceBudget,
            isPayingPeer: options.isPayingPeer,
            timeoutMs: options.requestTimeoutMs,
            allowIncomingPeer: options.allowIncomingPeer,
            skipLocalLookup: options.skipLocalLookup,
            skipLocalCacheWrite: options.skipLocalCacheWrite,
        });
    }
    fetch(hashHex, peerId, htl, signal) {
        if (this.closed)
            return Promise.reject(new Error('FIPS worker P2P provider is closed'));
        if (htl !== undefined && (!Number.isInteger(htl) || htl < 0 || htl > TCP_BLOB_MAX_HTL)) {
            throw new Error('TCP/FIPS blob HTL is invalid');
        }
        const hash = parseHash(hashHex);
        return this.fetchHash(hash, peerId, htl, signal);
    }
    async fetchHash(hash, peerId, requestedHtl, signal) {
        if (peerId) {
            const routes = await this.routes(false, false, false);
            const known = routes.find((route) => route.peerId === peerId);
            return this.transport.get(hash, [peerId], effectiveHtl(known, requestedHtl), signal);
        }
        // Use already admitted/probed routes immediately without stalling every fetch
        // behind a 1s probe timeout against non-blob peers (e.g. WebSocket seeds).
        const existing = await this.routes(false, false, false);
        if (existing.length > 0) {
            void this.discoverProviders();
            return this.fetchRoutes(hash, existing, requestedHtl, signal);
        }
        const routes = await this.routes(true, true, true);
        return this.fetchRoutes(hash, routes, requestedHtl, signal);
    }
    async listPeerIds() {
        if (this.closed)
            return [];
        return (await this.routes(false, true, false)).map((route) => route.peerId);
    }
    invalidatePeer(peerId) {
        if (this.closed)
            return;
        this.transport.invalidatePeer(peerId);
        this.probed.delete(peerId);
    }
    close() {
        if (this.closed)
            return;
        this.closed = true;
        this.notifyFirstAvailable();
        void this.transport.close();
    }
    combineRoutes(explicit) {
        const configured = new Set(explicit.map(({ peerId }) => peerId.trim()));
        const activeCandidates = this.options.candidatePeerIds
            ? new Set(this.options.candidatePeerIds())
            : null;
        const discovered = [...this.probed]
            .filter(([peerId, status]) => (status.available
            && !configured.has(peerId)
            && (!activeCandidates || activeCandidates.has(peerId))))
            .map(([peerId]) => ({ peerId, htl: this.discoveredHtl }));
        return normalizeRoutes([...explicit, ...discovered]);
    }
    async routes(waitForDiscovery = true, discoverWhenEmpty = true, returnOnFirstAvailable = false) {
        const source = this.options.providerRoutes;
        const explicit = source ? (typeof source === 'function' ? await source() : source) : [];
        const existing = this.combineRoutes(explicit);
        if (waitForDiscovery || (discoverWhenEmpty && existing.length === 0)) {
            await this.discoverProviders(returnOnFirstAvailable);
            return this.combineRoutes(explicit);
        }
        return existing;
    }
    notifyFirstAvailable() {
        if (this.firstAvailableWaiters.size === 0)
            return;
        const waiters = [...this.firstAvailableWaiters];
        this.firstAvailableWaiters.clear();
        for (const wake of waiters)
            wake();
    }
    /** Bounded service negotiation; ordinary FIPS peers are never assumed to serve files. */
    async discoverProviders(returnOnFirstAvailable = false) {
        if (this.closed || !this.options.candidatePeerIds)
            return;
        if (!this.discovery) {
            this.discovery = (async () => {
                // Re-read admission after every batch: another peer can connect while a seed
                // probe is in flight. Bound total work and concurrent streams per pass.
                for (let probes = 0; probes < 16 && !this.closed;) {
                    const candidates = [...new Set(this.options.candidatePeerIds())].slice(0, 16);
                    for (const peer of this.probed.keys())
                        if (!candidates.includes(peer))
                            this.probed.delete(peer);
                    const now = Date.now();
                    const pending = candidates.filter((peer) => (this.probed.get(peer)?.retryAt ?? 0) <= now).slice(0, 4);
                    if (pending.length === 0)
                        break;
                    probes += pending.length;
                    await Promise.all(pending.map(async (peer) => {
                        const available = await this.transport.probe(peer);
                        if (this.closed)
                            return;
                        const prevFailures = this.probed.get(peer)?.failures ?? 0;
                        const failures = available ? 0 : prevFailures + 1;
                        const retryDelayMs = available
                            ? 60_000
                            : Math.min(300_000, 10_000 * (2 ** Math.min(5, failures - 1)));
                        this.probed.set(peer, { available, retryAt: Date.now() + retryDelayMs, failures });
                        if (available)
                            this.notifyFirstAvailable();
                    }));
                }
            })().finally(() => {
                this.discovery = null;
                this.notifyFirstAvailable();
            });
        }
        if (!returnOnFirstAvailable)
            return this.discovery;
        // On cold fetch, resolve as soon as any provider probes positive without
        // stalling for a full 1s timeout behind a non-blob WebSocket seed.
        const activeCandidates = new Set(this.options.candidatePeerIds());
        for (const [peer, status] of this.probed) {
            if (status.available && activeCandidates.has(peer))
                return;
        }
        const currentDiscovery = this.discovery;
        await new Promise((resolve) => {
            let settled = false;
            const done = () => {
                if (settled)
                    return;
                settled = true;
                this.firstAvailableWaiters.delete(done);
                resolve();
            };
            this.firstAvailableWaiters.add(done);
            void currentDiscovery.finally(done);
        });
    }
    async fetchRoutes(hash, routes, requestedHtl, signal) {
        const groups = new Map();
        for (const route of routes) {
            const htl = effectiveHtl(route, requestedHtl);
            const peers = groups.get(htl) ?? [];
            peers.push(route.peerId);
            groups.set(htl, peers);
        }
        if (groups.size === 0)
            return this.transport.get(hash, [], undefined, signal);
        const raceAbort = new AbortController();
        const onAbort = () => {
            if (!raceAbort.signal.aborted)
                raceAbort.abort(signal?.reason);
        };
        if (signal?.aborted)
            onAbort();
        else
            signal?.addEventListener('abort', onAbort, { once: true });
        try {
            const attempts = [...groups].map(async ([htl, peers]) => {
                try {
                    return { kind: 'result', data: await this.transport.get(hash, peers, htl, raceAbort.signal) };
                }
                catch (error) {
                    return { kind: 'failed', error };
                }
            });
            const pending = new Map(attempts.map((attempt, index) => [
                index,
                attempt.then((result) => [index, result]),
            ]));
            const failures = [];
            let misses = 0;
            while (pending.size > 0) {
                const [index, result] = await Promise.race(pending.values());
                pending.delete(index);
                if (result.kind === 'result' && result.data) {
                    if (!raceAbort.signal.aborted)
                        raceAbort.abort(new Error('TCP/FIPS blob satisfied by another route'));
                    return result.data;
                }
                if (result.kind === 'result')
                    misses += 1;
                else
                    failures.push(result.error);
            }
            if (failures.length === 0 && misses === groups.size)
                return null;
            throw new AggregateError(failures, 'TCP/FIPS blob availability is uncertain');
        }
        finally {
            signal?.removeEventListener('abort', onAbort);
            if (!raceAbort.signal.aborted)
                raceAbort.abort(new Error('TCP/FIPS blob route race ended'));
        }
    }
}
function effectiveHtl(route, requestedHtl) {
    // An authenticated same-host route is terminal and must remain local-only.
    if (route?.htl === 0)
        return 0;
    return requestedHtl ?? route?.htl ?? TCP_BLOB_DEFAULT_HTL;
}
export function createFipsWorkerP2PProvider(options) {
    return new FipsWorkerP2PProvider(options);
}
/** Convert an authenticated FSP local-instance roster into local-only blob routes. */
export function blobRoutesFromCapabilityRoster(advertisements) {
    return normalizeRoutes(advertisements.flatMap((advertisement) => {
        const capability = advertisement.capabilities
            .filter(({ name, fspPort }) => (name === HASHTREE_BLOB_CAPABILITY && fspPort === TCP_BLOB_SERVICE_PORT))
            .sort((left, right) => (right.priority ?? 0) - (left.priority ?? 0))[0];
        return capability
            ? [{ peerId: advertisement.peerId, htl: 0, priority: capability.priority ?? 0 }]
            : [];
    }));
}
function normalizeRoutes(routes) {
    const normalized = routes.map((route) => {
        const peerId = route.peerId.trim();
        const priority = route.priority ?? 0;
        if (!peerId)
            throw new Error('TCP/FIPS blob provider identity is empty');
        if (!Number.isInteger(route.htl) || route.htl < 0 || route.htl > TCP_BLOB_MAX_HTL) {
            throw new Error('TCP/FIPS blob HTL is invalid');
        }
        if (!Number.isInteger(priority) || priority < -0x8000 || priority > 0x7fff) {
            throw new Error('TCP/FIPS blob provider priority is invalid');
        }
        return { peerId, htl: route.htl, priority };
    }).sort((left, right) => (right.priority - left.priority
        || left.peerId.localeCompare(right.peerId)
        || left.htl - right.htl));
    const peers = new Set();
    return normalized.filter(({ peerId }) => {
        if (peers.has(peerId))
            return false;
        peers.add(peerId);
        return true;
    });
}
function parseHash(hashHex) {
    const normalized = hashHex.trim();
    if (!/^[0-9a-f]{64}$/i.test(normalized)) {
        throw new Error('Hashtree block hash must be 32-byte hex');
    }
    return fromHex(normalized);
}
//# sourceMappingURL=workerProvider.js.map