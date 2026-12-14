import { fromHex, toHex } from '@hashtree/core';
export const DEFAULT_P2P_BLOB_HTL = 4;
const DEFAULT_CACHE_MAX_BYTES = 16 * 1024 * 1024;
const DEFAULT_MAX_FORWARD_CONCURRENCY = 16;
const MAX_QUEUED_FORWARDS = 64;
const COALESCE_WAIT_MS = 3_500;
const HINT_PEER_TTL_MS = 30_000;
const HINT_MAX_CONSECUTIVE_MISSES = 2;
const FORWARD_PEER_TTL_MS = 30_000;
const LOCAL_PROBE_HEDGE_MS = 500;
const FORWARD_HEDGE_MS = 700;
const SCORE_DECAY = 0.85;
/**
 * Adaptive, cycle-free P2P blob router for FIPS/WebRTC mesh delivery.
 *
 * - Hint-peer-first lookup: prioritizes the peer that recently delivered a fresh root
 *   or announcement event over pubsub (causally acyclic tree toward the publisher).
 * - Strict-HTL coalescing & bounded forwarding: inbound requests only coalesce onto an
 *   in-flight fetch with strictly lower outbound HTL (or a single-parent hint fetch),
 *   preventing circular wait-for deadlocks across any mesh topology.
 * - Non-premature hedging with cancellation: MISSING replies fail over in ~1 RTT while
 *   slower peers are aborted immediately once a verified reply arrives.
 * - Hot in-memory LRU cache: re-seeds active blocks directly from RAM without repeated
 *   persistent-store reads.
 */
export class P2PBlobRouter {
    localStore;
    readLocalBlob;
    getConnectedPeerIds;
    fetchFromPeer;
    cacheMaxBytes;
    maxForwardConcurrency;
    maxHtl;
    skipLocalCacheWrite;
    peerResourceBudget;
    cache = new Map();
    cacheBytes = 0;
    peerScores = new Map();
    forwardPeers = new Map();
    inFlight = new Map();
    forwardWaiters = [];
    latestHintPeer = null;
    latestHintAt = 0;
    hintConsecutiveMisses = 0;
    activeForwards = 0;
    closed = false;
    cachedStore;
    constructor(options) {
        this.localStore = options.localStore;
        this.readLocalBlob = options.readLocalBlob;
        this.getConnectedPeerIds = options.getConnectedPeerIds;
        this.fetchFromPeer = options.fetchFromPeer;
        this.cacheMaxBytes = options.cacheMaxBytes ?? DEFAULT_CACHE_MAX_BYTES;
        this.maxForwardConcurrency = options.maxForwardConcurrency ?? DEFAULT_MAX_FORWARD_CONCURRENCY;
        this.maxHtl = options.maxHtl ?? DEFAULT_P2P_BLOB_HTL;
        this.skipLocalCacheWrite = options.skipLocalCacheWrite === true;
        this.peerResourceBudget = options.peerResourceBudget;
        this.cachedStore = {
            put: async (hash, data) => {
                const key = toHex(hash);
                const stored = await this.localStore.put(hash, data);
                if (stored)
                    this.putCache(key, data);
                return stored;
            },
            get: async (hash) => this.getLocal(hash),
            has: async (hash) => this.cache.has(toHex(hash)) || this.localStore.has(hash),
            delete: async (hash) => {
                this.deleteCache(toHex(hash));
                return this.localStore.delete(hash);
            },
        };
    }
    /** Record a peer that recently delivered a fresh root or content announcement. */
    observePeerHint(peerId) {
        if (!peerId || this.closed)
            return;
        const normalized = peerId.trim().toLowerCase();
        if (!normalized)
            return;
        if (this.latestHintPeer !== normalized) {
            this.hintConsecutiveMisses = 0;
        }
        this.latestHintPeer = normalized;
        this.latestHintAt = Date.now();
    }
    /** Fetch a blob via explicit peer passthrough or adaptive hint-guided mesh routing. */
    async fetch(hashHex, peerId, htl, signal) {
        if (this.closed || signal?.aborted)
            return null;
        const normalizedHash = hashHex.trim().toLowerCase();
        const cached = this.getCached(normalizedHash);
        if (cached)
            return cached;
        if (peerId) {
            const effectiveHtl = htl ?? this.maxHtl;
            const data = await this.fetchFromPeer(normalizedHash, peerId, effectiveHtl, signal);
            if (data) {
                this.putCache(normalizedHash, data);
                return data.slice();
            }
            return null;
        }
        const requestedHtl = Math.max(0, Math.min(this.maxHtl, htl ?? this.maxHtl));
        const data = await this.fetchCoalesced(fromHex(normalizedHash), normalizedHash, undefined, requestedHtl, true, signal);
        return data ? data.slice() : null;
    }
    /** Serve an inbound FIPS blob request from RAM/store, safe coalescing, or bounded forwarding. */
    async serveBlob(hash, fromPeerId, signal, incomingHtl) {
        if (this.closed || signal.aborted)
            return null;
        const local = this.readLocalBlob
            ? await this.readLocalBlob(hash, fromPeerId, signal)
            : await this.getLocal(hash);
        if (local)
            return local;
        const hashHex = toHex(hash);
        const caller = fromPeerId.trim().toLowerCase();
        const pending = this.inFlight.get(hashHex);
        const activeHint = this.activeHintPeer();
        const canCoalesce = !!pending && (pending.outboundHtl < incomingHtl
            || (pending.isHintPeerOnly && caller !== activeHint));
        if (canCoalesce && pending) {
            const coalesced = await this.awaitInFlight(pending, COALESCE_WAIT_MS, signal);
            if (coalesced)
                return coalesced.slice();
            if (this.closed || signal.aborted)
                return null;
            const landed = await this.getLocal(hash);
            if (landed)
                return landed;
        }
        if (incomingHtl <= 0 || signal.aborted || this.closed) {
            return null;
        }
        if (this.peerResourceBudget?.enabled && !this.peerResourceBudget.allowForwardingForPeer(caller)) {
            this.peerResourceBudget.noteForwardingClamped();
            return null;
        }
        const acquired = await this.acquireForwardSlot(signal, caller);
        if (!acquired || signal.aborted || this.closed) {
            return null;
        }
        try {
            // Re-check local cache / coalescing in case an earlier forward landed the block while queued.
            const cachedAfterWait = await this.getLocal(hash);
            if (cachedAfterWait)
                return cachedAfterWait;
            const nextHtl = Math.min(this.maxHtl - 1, Math.max(0, incomingHtl - 1));
            const data = await this.fetchCoalesced(hash, hashHex, caller, nextHtl, false, signal);
            return data ? data.slice() : null;
        }
        finally {
            this.releaseForwardSlot();
        }
    }
    close() {
        if (this.closed)
            return;
        this.closed = true;
        const reason = new Error('P2P blob router is closed');
        for (const entry of this.inFlight.values()) {
            if (!entry.abort.signal.aborted)
                entry.abort.abort(reason);
        }
        while (this.forwardWaiters.length > 0) {
            this.forwardWaiters.shift()?.evict();
        }
        this.cache.clear();
        this.cacheBytes = 0;
        this.inFlight.clear();
        this.peerScores.clear();
        this.forwardPeers.clear();
        this.latestHintPeer = null;
        this.hintConsecutiveMisses = 0;
    }
    acquireForwardSlot(signal, callerPeerId) {
        if (this.closed || signal.aborted)
            return Promise.resolve(false);
        if (this.activeForwards < this.maxForwardConcurrency) {
            this.activeForwards += 1;
            return Promise.resolve(true);
        }
        const priority = callerPeerId ? (this.peerResourceBudget?.priorityForPeer(callerPeerId) ?? 0) : 0;
        if (this.forwardWaiters.length >= MAX_QUEUED_FORWARDS) {
            // Allow a higher-tier peer (helpful/paying) to preempt the tail lower-tier waiter.
            const tail = this.forwardWaiters[this.forwardWaiters.length - 1];
            if (!tail || priority <= tail.priority) {
                return Promise.resolve(false);
            }
            this.forwardWaiters.pop()?.evict();
        }
        return new Promise((resolve) => {
            let settled = false;
            const evict = () => {
                if (settled)
                    return;
                settled = true;
                signal.removeEventListener('abort', onAbort);
                resolve(false);
            };
            const waiter = {
                priority,
                evict,
                wake: () => {
                    if (settled)
                        return;
                    settled = true;
                    signal.removeEventListener('abort', onAbort);
                    if (this.closed || signal.aborted) {
                        this.drainForwardWaiters();
                        resolve(false);
                        return;
                    }
                    this.activeForwards += 1;
                    resolve(true);
                },
            };
            const onAbort = () => {
                if (settled)
                    return;
                const idx = this.forwardWaiters.indexOf(waiter);
                if (idx >= 0)
                    this.forwardWaiters.splice(idx, 1);
                evict();
            };
            signal.addEventListener('abort', onAbort, { once: true });
            let insertAt = this.forwardWaiters.length;
            while (insertAt > 0 && this.forwardWaiters[insertAt - 1].priority < priority) {
                insertAt -= 1;
            }
            this.forwardWaiters.splice(insertAt, 0, waiter);
        });
    }
    releaseForwardSlot() {
        this.activeForwards = Math.max(0, this.activeForwards - 1);
        this.drainForwardWaiters();
    }
    drainForwardWaiters() {
        while (!this.closed && this.activeForwards < this.maxForwardConcurrency && this.forwardWaiters.length > 0) {
            const next = this.forwardWaiters.shift();
            next?.wake();
        }
    }
    getCached(key) {
        const hit = this.cache.get(key);
        if (!hit)
            return null;
        this.cache.delete(key);
        this.cache.set(key, hit);
        return hit.slice();
    }
    async getLocal(hash) {
        const key = toHex(hash);
        const hit = this.getCached(key);
        if (hit)
            return hit;
        const stored = await this.localStore.get(hash);
        if (stored) {
            this.putCache(key, stored);
            return stored.slice();
        }
        return null;
    }
    putCache(key, data) {
        if (this.closed || data.byteLength === 0 || data.byteLength > this.cacheMaxBytes)
            return;
        const existing = this.cache.get(key);
        if (existing) {
            this.cache.delete(key);
            this.cache.set(key, existing);
            return;
        }
        const copy = data.slice();
        while (this.cacheBytes + copy.byteLength > this.cacheMaxBytes && this.cache.size > 0) {
            const oldestKey = this.cache.keys().next().value;
            if (oldestKey === undefined)
                break;
            const oldest = this.cache.get(oldestKey);
            this.cache.delete(oldestKey);
            this.cacheBytes -= oldest.byteLength;
        }
        this.cache.set(key, copy);
        this.cacheBytes += copy.byteLength;
    }
    deleteCache(key) {
        const existing = this.cache.get(key);
        if (!existing)
            return;
        this.cache.delete(key);
        this.cacheBytes -= existing.byteLength;
    }
    activeHintPeer() {
        if (!this.latestHintPeer)
            return null;
        if (this.hintConsecutiveMisses >= HINT_MAX_CONSECUTIVE_MISSES)
            return null;
        if (Date.now() - this.latestHintAt > HINT_PEER_TTL_MS)
            return null;
        return this.latestHintPeer;
    }
    isKnownForwardPeer(peerId, now = Date.now()) {
        const until = this.forwardPeers.get(peerId);
        if (until === undefined)
            return false;
        if (until <= now) {
            this.forwardPeers.delete(peerId);
            return false;
        }
        return true;
    }
    scorePeerBase(peerId) {
        const s = this.peerScores.get(peerId);
        const reliability = s ? (s.hits + 1) / (s.hits + s.misses + 2) : 0.5;
        const latency = s ? 50 / (s.rttMs + 50) : 0.5;
        return 0.7 * reliability + 0.3 * latency;
    }
    scorePeer(peerId) {
        const hintBoost = peerId === this.activeHintPeer() ? 0.5 : 0;
        return this.scorePeerBase(peerId) + hintBoost;
    }
    recordOutcome(peerId, hit, rttMs) {
        const prev = this.peerScores.get(peerId) ?? { hits: 0, misses: 0, rttMs: rttMs ?? 80 };
        prev.hits = prev.hits * SCORE_DECAY + (hit ? 1 : 0);
        prev.misses = prev.misses * SCORE_DECAY + (hit ? 0 : 1);
        if (hit && rttMs !== undefined) {
            prev.rttMs = prev.rttMs * 0.8 + Math.max(1, rttMs) * 0.2;
        }
        this.peerScores.set(peerId, prev);
        if (peerId === this.latestHintPeer) {
            if (hit) {
                this.hintConsecutiveMisses = 0;
            }
            else {
                this.hintConsecutiveMisses += 1;
            }
        }
    }
    async orderPeers(excludePeerId, stripeSeed) {
        const rawPeers = await this.getConnectedPeerIds();
        const unique = new Set();
        for (const raw of rawPeers) {
            const peer = raw.trim().toLowerCase();
            if (peer && peer !== excludePeerId)
                unique.add(peer);
        }
        return [...unique].sort((a, b) => {
            const diff = this.scorePeer(b) - this.scorePeer(a);
            if (Math.abs(diff) > 0.1)
                return diff;
            if (stripeSeed)
                return stripeRank(stripeSeed, a) - stripeRank(stripeSeed, b);
            return a.localeCompare(b);
        });
    }
    async fetchWave(hashHex, peers, htl, maxPeers, maxConcurrent, hedgeMs, signal, onWinner, penalizeMiss = true) {
        const targets = peers.slice(0, maxPeers);
        if (targets.length === 0 || this.closed || signal.aborted)
            return null;
        const waveAbort = new AbortController();
        const onOuterAbort = () => {
            if (!waveAbort.signal.aborted)
                waveAbort.abort(signal.reason);
        };
        signal.addEventListener('abort', onOuterAbort, { once: true });
        const active = new Set();
        let cursor = 0;
        let found = null;
        const launchNext = () => {
            if (cursor >= targets.length || found || this.closed || waveAbort.signal.aborted)
                return;
            const peer = targets[cursor++];
            const startedAt = Date.now();
            const attempt = this.fetchFromPeer(hashHex, peer, htl, waveAbort.signal)
                .then((data) => {
                if (data) {
                    this.recordOutcome(peer, true, Date.now() - startedAt);
                    if (!found) {
                        found = data;
                        onWinner?.(peer);
                        if (!waveAbort.signal.aborted)
                            waveAbort.abort(new Error('P2P blob satisfied by sibling peer'));
                    }
                }
                else if (!waveAbort.signal.aborted && penalizeMiss) {
                    this.recordOutcome(peer, false);
                }
                return data;
            })
                .catch(() => {
                if (!waveAbort.signal.aborted && penalizeMiss)
                    this.recordOutcome(peer, false);
                return null;
            })
                .finally(() => {
                active.delete(attempt);
            });
            active.add(attempt);
        };
        try {
            launchNext();
            while (active.size > 0 && !found && !this.closed && !waveAbort.signal.aborted) {
                if (cursor < targets.length && active.size < maxConcurrent) {
                    const outcome = await raceWithHedge(active, hedgeMs, waveAbort.signal);
                    if (found || this.closed || waveAbort.signal.aborted)
                        break;
                    if (outcome === 'hedge' || active.size < maxConcurrent)
                        launchNext();
                }
                else {
                    await Promise.race(active);
                    if (found || this.closed || waveAbort.signal.aborted)
                        break;
                    if (cursor < targets.length && active.size < maxConcurrent)
                        launchNext();
                }
            }
            return found;
        }
        finally {
            signal.removeEventListener('abort', onOuterAbort);
            if (!waveAbort.signal.aborted)
                waveAbort.abort(new Error('P2P blob wave ended'));
        }
    }
    async runLocalFetch(entry, hashHex, peers, excludePeerId, htl) {
        const signal = entry.abort.signal;
        const hintPeer = this.activeHintPeer();
        const hintScore = hintPeer ? this.scorePeerBase(hintPeer) : 0;
        const hasProvenBetterPeer = !!hintPeer && peers.some((peer) => {
            if (peer === hintPeer)
                return false;
            const stats = this.peerScores.get(peer);
            return !!stats && stats.hits >= 1 && this.scorePeerBase(peer) > hintScore;
        });
        if (hintPeer && peers.includes(hintPeer) && !hasProvenBetterPeer) {
            entry.outboundHtl = Math.min(this.maxHtl, htl);
            entry.isHintPeerOnly = true;
            const direct = await this.fetchWave(hashHex, [hintPeer], entry.outboundHtl, 1, 1, FORWARD_HEDGE_MS, signal);
            entry.isHintPeerOnly = false;
            if (direct || this.closed || signal.aborted)
                return direct;
            const others = peers.filter((peer) => peer !== hintPeer);
            if (others.length === 0)
                return null;
            return this.fetchLocalThenForward(entry, hashHex, others, excludePeerId, htl, signal);
        }
        return this.fetchLocalThenForward(entry, hashHex, peers, excludePeerId, htl, signal);
    }
    async fetchLocalThenForward(entry, hashHex, peers, excludePeerId, htl, signal) {
        const now = Date.now();
        // If our top-ranked peer is a recently proven forwarder (e.g. a 2-hop relay),
        // skip the doomed HTL=0 round trip and ask with forwarding HTL directly.
        if (htl > 0 && peers.length > 0 && this.isKnownForwardPeer(peers[0], now)) {
            entry.outboundHtl = htl;
            return this.fetchWave(hashHex, peers, htl, Math.min(2, peers.length), 1, FORWARD_HEDGE_MS, signal, (winner) => { this.forwardPeers.set(winner, Date.now() + FORWARD_PEER_TTL_MS); });
        }
        entry.outboundHtl = 0;
        const probed = await this.fetchWave(hashHex, peers, 0, Math.min(4, peers.length), 2, LOCAL_PROBE_HEDGE_MS, signal, (winner) => { this.forwardPeers.delete(winner); }, htl <= 0);
        if (probed || htl <= 0 || this.closed || signal.aborted)
            return probed;
        const refreshed = await this.orderPeers(excludePeerId, hashHex);
        entry.outboundHtl = htl;
        return this.fetchWave(hashHex, refreshed, htl, Math.min(2, refreshed.length), 1, FORWARD_HEDGE_MS, signal, (winner) => { this.forwardPeers.set(winner, Date.now() + FORWARD_PEER_TTL_MS); });
    }
    async runForwardFetch(entry, hashHex, peers, htl) {
        const hintPeer = this.activeHintPeer();
        const ordered = hintPeer && peers.includes(hintPeer)
            ? [hintPeer, ...peers.filter((peer) => peer !== hintPeer)]
            : peers;
        entry.outboundHtl = htl;
        entry.isHintPeerOnly = ordered[0] === hintPeer;
        try {
            return await this.fetchWave(hashHex, ordered, htl, Math.min(2, ordered.length), 1, FORWARD_HEDGE_MS, entry.abort.signal);
        }
        finally {
            entry.isHintPeerOnly = false;
        }
    }
    fetchCoalesced(hash, hashHex, excludePeerId, htl, isLocal, signal) {
        const existing = this.inFlight.get(hashHex);
        if (existing && (isLocal || existing.outboundHtl < htl)) {
            return this.awaitInFlight(existing, undefined, signal);
        }
        const entry = {
            promise: Promise.resolve(null),
            outboundHtl: isLocal ? 0 : htl,
            isHintPeerOnly: false,
            waiters: 0,
            abort: new AbortController(),
        };
        const task = (async () => {
            const local = await this.getLocal(hash);
            if (local)
                return local;
            const peers = await this.orderPeers(excludePeerId, hashHex);
            if (peers.length === 0 || this.closed || entry.abort.signal.aborted)
                return null;
            const found = isLocal
                ? await this.runLocalFetch(entry, hashHex, peers, excludePeerId, htl)
                : await this.runForwardFetch(entry, hashHex, peers, htl);
            if (found && !this.closed) {
                this.putCache(hashHex, found);
                if (!isLocal || !this.skipLocalCacheWrite) {
                    void this.localStore.put(hash, found.slice()).catch(() => false);
                }
            }
            return found;
        })().finally(() => {
            if (this.inFlight.get(hashHex) === entry) {
                this.inFlight.delete(hashHex);
            }
        });
        entry.promise = task;
        if (!existing || entry.outboundHtl < existing.outboundHtl) {
            this.inFlight.set(hashHex, entry);
        }
        return this.awaitInFlight(entry, undefined, signal);
    }
    awaitInFlight(entry, timeoutMs, signal) {
        if (signal?.aborted || this.closed)
            return Promise.resolve(null);
        entry.waiters += 1;
        return new Promise((resolve) => {
            let settled = false;
            const finish = (value, aborted) => {
                if (settled)
                    return;
                settled = true;
                if (timer !== undefined)
                    clearTimeout(timer);
                signal?.removeEventListener('abort', onAbort);
                entry.waiters = Math.max(0, entry.waiters - 1);
                if (aborted && entry.waiters === 0 && !entry.abort.signal.aborted) {
                    entry.abort.abort(signal?.reason ?? new Error('P2P blob request was cancelled'));
                }
                resolve(value);
            };
            const onAbort = () => finish(null, true);
            const timer = timeoutMs !== undefined ? setTimeout(() => finish(null, false), timeoutMs) : undefined;
            signal?.addEventListener('abort', onAbort, { once: true });
            entry.promise.then((value) => finish(value, false), () => finish(null, false));
        });
    }
}
function raceWithHedge(active, hedgeMs, signal) {
    let timer;
    let onAbort;
    const hedge = new Promise((resolve) => {
        onAbort = () => resolve('abort');
        if (signal.aborted) {
            resolve('abort');
            return;
        }
        signal.addEventListener('abort', onAbort, { once: true });
        timer = setTimeout(() => resolve('hedge'), hedgeMs);
    });
    return Promise.race([...active, hedge]).finally(() => {
        if (timer !== undefined)
            clearTimeout(timer);
        if (onAbort)
            signal.removeEventListener('abort', onAbort);
    });
}
function stripeRank(hashHex, peerId) {
    let acc = 2166136261;
    for (let i = 0; i < hashHex.length; i += 2) {
        acc ^= hashHex.charCodeAt(i);
        acc = Math.imul(acc, 16777619);
    }
    for (let i = 0; i < peerId.length; i += 1) {
        acc ^= peerId.charCodeAt(i);
        acc = Math.imul(acc, 16777619);
    }
    return acc >>> 0;
}
//# sourceMappingURL=p2pBlobRouter.js.map