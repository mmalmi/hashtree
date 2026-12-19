import { UploadRateLimiter } from './uploadRateLimiter.js';
import { PeerResourceBudget, } from './peerResourceBudget.js';
import { TCP_BLOB_V2_VERSION, TcpBlobV2ClientPool, V2UnsupportedError, serveV2Connection, } from './tcpBlobMux.js';
import { FipsTcpEndpoint, State, } from '@fips/tcp';
import { sha256 } from '@hashtree/core';
import { bytesEqual, checkHtl, combineSignals, decodeTcpBlobRequest, decodeTcpBlobResponseHeader, encodeTcpBlobRequest, encodeTcpBlobResponseHeader, HEADER_BYTES, normalizePeerKey, randomIsnSeed, REQUEST_BYTES, sleep, TCP_BLOB_DEFAULT_HTL, TCP_BLOB_MAGIC, TCP_BLOB_MAX_BYTES, TCP_BLOB_MAX_HTL, TCP_BLOB_SERVICE_PORT, TCP_BLOB_VERSION, withAbort, } from './tcpBlobWire.js';
export { decodeTcpBlobRequest, decodeTcpBlobResponseHeader, encodeTcpBlobRequest, encodeTcpBlobResponseHeader, TCP_BLOB_DEFAULT_HTL, TCP_BLOB_MAGIC, TCP_BLOB_MAX_BYTES, TCP_BLOB_MAX_HTL, TCP_BLOB_SERVICE_PORT, TCP_BLOB_VERSION, };
const IO_CHUNK_BYTES = 64 * 1024;
const POLL_INTERVAL_MS = 25;
const CORRUPT_PEER_COOLDOWN_MS = 30_000;
const MAX_COOLED_PEERS = 256;
export class PeerBlobHashMismatch extends Error {
    constructor() { super('TCP/FIPS blob hash mismatch'); }
}
/** Hash-verified Hashtree blobs carried by one reliable TCP/FIPS stream per request. */
export class TcpBlobTransport {
    options;
    tcp;
    timeoutMs;
    fallbackTimer;
    acceptScheduled = false;
    accepting = false;
    polling = false;
    peerActivitySeq = new Map();
    waitersByPeer = new Map();
    scheduledWakePeers = new Set();
    activeWaiterCount = 0;
    activeServingCount = 0;
    lifetime = new AbortController();
    outgoing = new Set();
    closing;
    get closed() { return this.lifetime.signal.aborted; }
    serving = new Set();
    corruptPeers = new Map();
    uploadRateLimiter;
    peerResourceBudget;
    v2Pool;
    constructor(options) {
        this.options = options;
        this.timeoutMs = options.timeoutMs ?? 5_500;
        this.uploadRateLimiter = new UploadRateLimiter({ bytesPerSecond: options.getUploadLimitBytesPerSecond?.() });
        this.peerResourceBudget = options.peerResourceBudget ?? new PeerResourceBudget({
            policy: options.peerResourcePolicy,
            defaultEnabled: false,
            isPayingPeer: options.isPayingPeer,
        });
        if (options.peerResourceBudget && options.isPayingPeer) {
            this.peerResourceBudget.setPayingPeerChecker(options.isPayingPeer);
        }
        const notifying = new NotifyingEndpoint(options.endpoint, (peer) => this.onPeerActivity(peer));
        // Cap receiveBuffer at 256 KiB: Chromium's WebRTC RTCDataChannel / dcsctp
        // unreliable buffer drops bursts above ~256 KiB and triggers TCP Reno RTO
        // stalls (~12 s on a 3 MiB blob), whereas 256 KiB streams cleanly without
        // packet-loss collapse while still providing 4x legacy 64 KiB WAN BDP.
        this.tcp = new FipsTcpEndpoint(notifying, TCP_BLOB_SERVICE_PORT, {
            sendBuffer: 1024 * 1024,
            receiveBuffer: 256 * 1024,
            maxReassemblySegments: 512,
            initialCwndSegments: 10,
            windowUpdateMinBytes: 32 * 1024,
            ackEverySegments: 2,
        }, randomIsnSeed());
        this.v2Pool = new TcpBlobV2ClientPool(this.createMuxHost());
    }
    async get(hash, peerIds, htl = TCP_BLOB_DEFAULT_HTL, signal) {
        this.lifetime.signal.throwIfAborted();
        signal?.throwIfAborted();
        checkHtl(htl);
        if (!this.options.skipLocalLookup) {
            const local = await this.whileOpen(() => this.verifiedGet(hash), signal);
            if (local)
                return local;
        }
        const allPeers = [...new Set(peerIds.map((peer) => peer.trim()).filter(Boolean))];
        if (allPeers.length === 0)
            throw new Error('no TCP/FIPS blob providers are available');
        const failures = new Map();
        let peers = this.selectPeers(allPeers, failures);
        const attemptTimeoutMs = Math.max(250, Math.floor(this.timeoutMs / 2));
        for (let sessionAttempt = 0; sessionAttempt < 2; sessionAttempt += 1) {
            const attemptAbort = new AbortController();
            const peerSignal = signal ? combineSignals(signal, attemptAbort.signal) : attemptAbort.signal;
            let data;
            try {
                data = await this.whileOpen(() => new Promise((resolve) => {
                    let remaining = peers.length;
                    let settled = false;
                    const finish = (reply) => {
                        if (settled)
                            return;
                        remaining--;
                        if (reply !== null || remaining === 0) {
                            settled = true;
                            if (reply !== null)
                                attemptAbort.abort(new Error('TCP/FIPS blob satisfied by another peer'));
                            resolve(reply);
                        }
                    };
                    for (const peer of peers) {
                        this.fetchFromPeer(peer, hash, attemptTimeoutMs, htl, peerSignal).then((reply) => {
                            if (settled)
                                return;
                            if (this.corruptPeers.size > 0)
                                this.corruptPeers.delete(peer);
                            failures.delete(peer);
                            finish(reply);
                        }, (error) => {
                            if (settled)
                                return;
                            if (error instanceof PeerBlobHashMismatch)
                                this.recordCorruptPeer(peer);
                            failures.set(peer, error);
                            finish(null);
                        });
                    }
                }), signal);
            }
            finally {
                if (!attemptAbort.signal.aborted)
                    attemptAbort.abort(new Error('TCP/FIPS blob attempt ended'));
            }
            if (data !== null || failures.size === 0)
                return data;
            // Retry interrupted direct links once; never amplify bad payloads or downstream aggregates.
            peers = peers.filter((peer) => isRetryablePeerFailure(failures.get(peer)));
            if (!peers.length)
                break;
        }
        throw new AggregateError(failures.values(), 'TCP/FIPS blob availability is uncertain');
    }
    invalidatePeer(peerId) {
        if (this.closed)
            return;
        this.v2Pool.closePeerSessions(peerId);
        this.v2Pool.clearV1Only(normalizePeerKey(peerId));
    }
    close() {
        if (this.closing)
            return this.closing;
        const reason = new Error('TCP/FIPS transport is closed');
        this.lifetime.abort(reason);
        const connectionsToAbort = [...this.outgoing];
        this.v2Pool.close();
        for (const controller of this.serving)
            controller.abort(reason);
        if (this.fallbackTimer !== undefined) {
            clearTimeout(this.fallbackTimer);
            this.fallbackTimer = undefined;
        }
        this.wakeWaiters();
        this.closing = Promise.all(connectionsToAbort.map((connection) => (this.tcp.abort(connection).catch(() => undefined)))).then(() => this.tcp.dispose());
        return this.closing;
    }
    selectPeers(allPeers, failures) {
        if (this.corruptPeers.size === 0)
            return allPeers;
        const now = Date.now();
        const fresh = [];
        const cooled = [];
        for (const peer of allPeers) {
            const until = this.corruptPeers.get(peer);
            if (until === undefined) {
                fresh.push(peer);
            }
            else if (until <= now) {
                this.corruptPeers.delete(peer);
                fresh.push(peer);
            }
            else {
                cooled.push(peer);
            }
        }
        if (fresh.length === 0)
            return allPeers;
        for (const peer of cooled)
            failures.set(peer, new PeerBlobHashMismatch());
        return fresh;
    }
    recordCorruptPeer(peer) {
        const now = Date.now();
        for (const [id, until] of this.corruptPeers) {
            if (until <= now)
                this.corruptPeers.delete(id);
        }
        this.corruptPeers.delete(peer);
        if (this.corruptPeers.size >= MAX_COOLED_PEERS) {
            const oldest = this.corruptPeers.keys().next().value;
            if (oldest !== undefined)
                this.corruptPeers.delete(oldest);
        }
        this.corruptPeers.set(peer, now + CORRUPT_PEER_COOLDOWN_MS);
    }
    async whileOpen(operation, signal) {
        this.lifetime.signal.throwIfAborted();
        signal?.throwIfAborted();
        const value = await withAbort(operation(), this.lifetime.signal, signal);
        this.lifetime.signal.throwIfAborted();
        signal?.throwIfAborted();
        return value;
    }
    /** A valid authenticated response proves the peer implements the blob service. */
    async probe(peerId) {
        try {
            await this.fetchFromPeer(peerId, new Uint8Array(32), Math.min(this.timeoutMs, 1_000), 0);
            return true;
        }
        catch {
            // Unavailable peers remain unknown; this is not a missing-content response.
            return false;
        }
    }
    createMuxHost() {
        return {
            tcp: this.tcp,
            lifetime: this.lifetime.signal,
            maxBytes: TCP_BLOB_MAX_BYTES,
            defaultTimeoutMs: this.timeoutMs,
            hashMismatchError: () => new PeerBlobHashMismatch(),
            getPeerActivitySeq: (peerKey) => this.peerActivitySeq.get(peerKey) ?? 0,
            waitForPeerActivity: (peerKey, sinceSeq, maxMs, signal, idle) => (this.waitForPeerActivity(peerKey, sinceSeq, maxMs, signal, idle)),
            ensureFallbackTimer: () => this.ensureFallbackTimer(),
            trackOutgoing: (connection) => { this.outgoing.add(connection); },
            untrackOutgoing: (connection) => { this.outgoing.delete(connection); },
            setServingActive: (delta) => {
                this.activeServingCount = Math.max(0, this.activeServingCount + delta);
                if (delta > 0)
                    this.ensureFallbackTimer();
            },
            writeAll: (connection, data, deadline, response, signal, peerKey, idleTimeoutMs) => (this.writeAll(connection, data, deadline, response, signal, peerKey, idleTimeoutMs)),
            readExact: (connection, size, deadline, signal, peerKey, idleTimeoutMs) => (this.readExact(connection, size, deadline, signal, peerKey, idleTimeoutMs)),
            serveBlob: (hash, peerId, signal, htl) => withAbort(this.options.serveBlob
                ? this.options.serveBlob(hash, peerId, signal, htl)
                : this.options.localStore.get(hash), signal),
            acquireInboundPeer: (peerId, signal) => this.peerResourceBudget.acquireInbound(peerId, signal),
            noteForwardingClamped: () => this.peerResourceBudget.noteForwardingClamped(),
            recordVerifiedDownload: (peerKey, bytes) => this.peerResourceBudget.recordVerifiedDownload(peerKey, bytes),
            cacheFetchedBlob: async (hash, data, signal) => {
                if (this.options.skipLocalCacheWrite)
                    return;
                await this.whileOpen(() => this.options.localStore.put(hash, data.slice()).catch(() => false), signal);
            },
            normalizePeerKey,
        };
    }
    async fetchFromPeer(peer, hash, attemptTimeoutMs, htl, signal) {
        const peerKey = normalizePeerKey(peer);
        if (!this.v2Pool.isV1Only(peerKey)) {
            try {
                return await this.whileOpen(() => this.v2Pool.fetch(peer, hash, attemptTimeoutMs, htl, signal), signal);
            }
            catch (error) {
                if (!(error instanceof V2UnsupportedError)) {
                    throw error;
                }
                this.v2Pool.markV1Only(peerKey);
                try {
                    return await this.fetchFromPeerV1(peer, hash, attemptTimeoutMs, htl, signal);
                }
                catch (v1Error) {
                    // If v1 also fails, the peer may have transiently disconnected or rejected
                    // admission rather than being a legacy v1-only daemon.
                    this.v2Pool.clearV1Only(peerKey);
                    throw v1Error;
                }
            }
        }
        return this.fetchFromPeerV1(peer, hash, attemptTimeoutMs, htl, signal);
    }
    async fetchFromPeerV1(peer, hash, attemptTimeoutMs, htl, signal) {
        const idleTimeoutMs = Math.max(250, attemptTimeoutMs);
        const deadline = Date.now() + idleTimeoutMs;
        const connection = await this.whileOpen(() => this.tcp.connect(peer).then((id) => {
            if (this.closed || signal?.aborted) {
                // A connect already queued in TCP can finish after transport shutdown.
                void this.tcp.abort(id).catch(() => undefined);
                throw this.closed ? this.lifetime.signal.reason : signal.reason;
            }
            this.outgoing.add(id);
            this.ensureFallbackTimer();
            return id;
        }), signal);
        let completed = false;
        const peerKey = normalizePeerKey(peer);
        try {
            await this.waitEstablished(connection, peerKey, deadline, signal);
            const request = encodeTcpBlobRequest(hash, htl);
            await this.writeAll(connection, request, Date.now() + idleTimeoutMs, false, signal, peerKey, idleTimeoutMs);
            const header = await this.readExact(connection, HEADER_BYTES, Date.now() + idleTimeoutMs, signal, peerKey, idleTimeoutMs);
            const response = decodeTcpBlobResponseHeader(header);
            if (!response.found) {
                completed = true;
                return null;
            }
            const streamIdleMs = Math.max(idleTimeoutMs, this.timeoutMs);
            const data = await this.readExact(connection, response.size, Date.now() + streamIdleMs, signal, peerKey, streamIdleMs);
            if (!bytesEqual(await this.whileOpen(() => sha256(data), signal), hash))
                throw new PeerBlobHashMismatch();
            this.peerResourceBudget.recordVerifiedDownload(peerKey, data.byteLength);
            if (!this.options.skipLocalCacheWrite) {
                await this.whileOpen(() => this.options.localStore.put(hash, data.slice()).catch(() => false), signal);
            }
            completed = true;
            return data;
        }
        finally {
            this.outgoing.delete(connection);
            if (!this.closed) {
                await (!completed || signal?.aborted ? this.tcp.abort(connection) : this.tcp.close(connection)).catch(() => undefined);
            }
        }
    }
    onPeerActivity(peer) {
        if (this.closed)
            return;
        const key = normalizePeerKey(peer);
        this.peerActivitySeq.set(key, (this.peerActivitySeq.get(key) ?? 0) + 1);
        // Coalesce back-to-back segments arriving in the same turn so readers drain
        // buffered bursts in one tcp.read() instead of emitting one window-update ACK per segment.
        if (!this.scheduledWakePeers.has(key)) {
            this.scheduledWakePeers.add(key);
            queueMicrotask(() => {
                this.scheduledWakePeers.delete(key);
                if (!this.closed)
                    this.wakePeerWaiters(key);
            });
        }
        this.scheduleAccept();
    }
    wakePeerWaiters(peerKey) {
        const waiters = this.waitersByPeer.get(peerKey);
        if (!waiters || waiters.size === 0)
            return;
        const pending = [...waiters];
        waiters.clear();
        this.waitersByPeer.delete(peerKey);
        for (const wake of pending)
            wake();
    }
    wakeWaiters() {
        if (this.waitersByPeer.size === 0)
            return;
        const all = [];
        for (const waiters of this.waitersByPeer.values()) {
            for (const wake of waiters)
                all.push(wake);
        }
        this.waitersByPeer.clear();
        for (const wake of all)
            wake();
    }
    hasActiveWork() {
        return this.outgoing.size > 0 || this.activeServingCount > 0 || this.activeWaiterCount > 0;
    }
    ensureFallbackTimer() {
        if (this.closed || this.fallbackTimer !== undefined || !this.hasActiveWork())
            return;
        this.fallbackTimer = setTimeout(() => {
            this.fallbackTimer = undefined;
            if (this.closed)
                return;
            void this.pollTick().finally(() => {
                if (!this.closed && this.hasActiveWork())
                    this.ensureFallbackTimer();
            });
        }, POLL_INTERVAL_MS);
    }
    scheduleAccept() {
        if (this.closed || this.acceptScheduled)
            return;
        this.acceptScheduled = true;
        queueMicrotask(() => {
            this.acceptScheduled = false;
            void this.drainAccept();
        });
    }
    async drainAccept() {
        if (this.closed || this.accepting)
            return;
        this.accepting = true;
        try {
            while (!this.closed) {
                const connection = await this.tcp.accept();
                if (connection === undefined || this.closed)
                    break;
                void this.serve(connection).catch(() => {
                    if (!this.closed)
                        return this.tcp.close(connection).catch(() => undefined);
                });
            }
        }
        finally {
            this.accepting = false;
            if (!this.closed && this.hasActiveWork())
                this.ensureFallbackTimer();
        }
    }
    async pollTick() {
        if (this.closed || this.polling)
            return;
        this.polling = true;
        try {
            await this.tcp.poll();
            await this.drainAccept();
        }
        finally {
            this.polling = false;
        }
    }
    async serve(connection) {
        const peerId = await this.tcp.peer(connection);
        if (!peerId || (this.options.allowIncomingPeer
            && !await this.options.allowIncomingPeer(peerId))) {
            await this.tcp.abort(connection).catch(() => undefined);
            return;
        }
        const peerKey = normalizePeerKey(peerId);
        const controller = new AbortController();
        this.serving.add(controller);
        this.activeServingCount += 1;
        this.ensureFallbackTimer();
        try {
            const prefix = await this.readExact(connection, 2, Date.now() + this.timeoutMs, controller.signal, peerKey, this.timeoutMs);
            if (prefix[0] !== TCP_BLOB_MAGIC) {
                throw new Error('invalid TCP/FIPS blob request');
            }
            if (prefix[1] === TCP_BLOB_V2_VERSION) {
                await serveV2Connection(this.createMuxHost(), connection, peerId, peerKey, controller);
                return;
            }
            if (prefix[1] !== TCP_BLOB_VERSION) {
                throw new Error('invalid TCP/FIPS blob request');
            }
            const timeout = setTimeout(() => controller.abort(new Error('TCP/FIPS serving timed out')), this.timeoutMs);
            try {
                const rest = await this.readExact(connection, REQUEST_BYTES - 2, Date.now() + this.timeoutMs, controller.signal, peerKey, this.timeoutMs);
                const request = new Uint8Array(REQUEST_BYTES);
                request.set(prefix, 0);
                request.set(rest, 2);
                const { hash, htl } = decodeTcpBlobRequest(request);
                if (this.closed)
                    controller.abort(new Error('TCP/FIPS transport is closed'));
                controller.signal.throwIfAborted();
                const permit = await this.peerResourceBudget.acquireInbound(peerId, controller.signal);
                if (!permit) {
                    await this.tcp.abort(connection).catch(() => undefined);
                    return;
                }
                let data;
                try {
                    let effectiveHtl = htl;
                    if (!permit.allowForwarding && effectiveHtl > 0) {
                        effectiveHtl = 0;
                        this.peerResourceBudget.noteForwardingClamped();
                    }
                    data = await withAbort(this.options.serveBlob
                        ? this.options.serveBlob(hash, peerId, controller.signal, effectiveHtl)
                        : this.options.localStore.get(hash), controller.signal);
                }
                finally {
                    permit.release();
                }
                clearTimeout(timeout);
                if (data && !bytesEqual(await sha256(data), hash))
                    throw new Error('local blob hash mismatch');
                const header = encodeTcpBlobResponseHeader(Boolean(data), data?.byteLength ?? 0);
                await this.writeAll(connection, header, Date.now() + this.timeoutMs, true, controller.signal, peerKey, this.timeoutMs);
                if (data) {
                    await this.writeAll(connection, data, Date.now() + this.timeoutMs, true, controller.signal, peerKey, this.timeoutMs);
                }
                await this.tcp.close(connection).catch(() => undefined);
            }
            finally {
                clearTimeout(timeout);
            }
        }
        finally {
            this.serving.delete(controller);
            this.activeServingCount = Math.max(0, this.activeServingCount - 1);
        }
    }
    async verifiedGet(hash) {
        const data = await this.options.localStore.get(hash);
        if (!data)
            return null;
        if (!bytesEqual(await sha256(data), hash))
            throw new Error('local blob hash mismatch');
        return data;
    }
    waitForPeerActivity(peerKey, sinceSeq, maxMs, signal, idle = false) {
        if ((this.peerActivitySeq.get(peerKey) ?? 0) !== sinceSeq) {
            this.lifetime.signal.throwIfAborted();
            signal?.throwIfAborted();
            return Promise.resolve();
        }
        return new Promise((resolve, reject) => {
            if (this.lifetime.signal.aborted) {
                reject(this.lifetime.signal.reason);
                return;
            }
            if (signal?.aborted) {
                reject(signal.reason);
                return;
            }
            let settled = false;
            const cleanup = () => {
                if (settled)
                    return;
                settled = true;
                clearTimeout(timer);
                const set = this.waitersByPeer.get(peerKey);
                if (set) {
                    set.delete(wake);
                    if (set.size === 0)
                        this.waitersByPeer.delete(peerKey);
                }
                if (!idle) {
                    this.activeWaiterCount = Math.max(0, this.activeWaiterCount - 1);
                }
                this.lifetime.signal.removeEventListener('abort', abort);
                signal?.removeEventListener('abort', abort);
            };
            const wake = () => {
                cleanup();
                resolve();
            };
            const abort = () => {
                cleanup();
                reject(this.lifetime.signal.aborted ? this.lifetime.signal.reason : signal.reason);
            };
            const timer = setTimeout(wake, Math.max(1, maxMs));
            if (idle) {
                timer.unref?.();
            }
            let set = this.waitersByPeer.get(peerKey);
            if (!set) {
                set = new Set();
                this.waitersByPeer.set(peerKey, set);
            }
            set.add(wake);
            if (!idle) {
                this.activeWaiterCount += 1;
                this.ensureFallbackTimer();
            }
            this.lifetime.signal.addEventListener('abort', abort, { once: true });
            signal?.addEventListener('abort', abort, { once: true });
        });
    }
    async waitEstablished(connection, peerKey, deadline, signal) {
        while (Date.now() < deadline) {
            const seq = this.peerActivitySeq.get(peerKey) ?? 0;
            if (await this.whileOpen(() => this.tcp.state(connection), signal) === State.Established)
                return;
            await this.waitForPeerActivity(peerKey, seq, Math.min(POLL_INTERVAL_MS, Math.max(1, deadline - Date.now())), signal);
        }
        throw new Error('TCP/FIPS connect timed out');
    }
    reserveUploadChunk(response, peerKey, remaining) {
        const limited = response && this.options.getUploadLimitBytesPerSecond !== undefined;
        if (limited)
            this.uploadRateLimiter.setBytesPerSecond(this.options.getUploadLimitBytesPerSecond());
        const capacity = limited ? this.uploadRateLimiter.getBytesPerSecond() : null;
        const budgetEnabled = response && this.peerResourceBudget.enabled && peerKey.length > 0;
        const budgetChunkCap = budgetEnabled ? this.peerResourceBudget.maxChunkBytesFor(peerKey) : null;
        const chunkCap = Math.min(IO_CHUNK_BYTES, capacity || IO_CHUNK_BYTES, budgetChunkCap || IO_CHUNK_BYTES);
        const size = Math.min(chunkCap, remaining);
        if (limited) {
            const reservation = this.uploadRateLimiter.reserve(size);
            if (!reservation.allowed)
                return { allowed: false, delayMs: reservation.delayMs };
        }
        let refund;
        if (budgetEnabled) {
            const reservation = this.peerResourceBudget.reserveUpload(peerKey, size);
            if (!reservation.allowed) {
                if (limited)
                    this.uploadRateLimiter.refund(size);
                return { allowed: false, delayMs: reservation.delayMs };
            }
            refund = reservation.refund;
        }
        return { allowed: true, size, reservedGlobal: limited, refund };
    }
    async writeAll(connection, data, deadline, response = false, signal, peerKey = '', idleTimeoutMs) {
        let offset = 0;
        const hardDeadline = idleTimeoutMs !== undefined
            ? Date.now() + Math.max(idleTimeoutMs * 8, this.timeoutMs * 6, 60_000)
            : deadline;
        let currentDeadline = deadline;
        while (offset < data.byteLength && Date.now() < currentDeadline) {
            this.lifetime.signal.throwIfAborted();
            signal?.throwIfAborted();
            const reservation = this.reserveUploadChunk(response, peerKey, data.byteLength - offset);
            if (!reservation.allowed) {
                if (!Number.isFinite(reservation.delayMs))
                    throw new Error('FIPS sharing allowance unavailable');
                await sleep(Math.min(reservation.delayMs, Math.max(1, currentDeadline - Date.now())), this.lifetime.signal, signal);
                continue;
            }
            const { size, reservedGlobal, refund } = reservation;
            const seq = this.peerActivitySeq.get(peerKey) ?? 0;
            let accepted = 0;
            try {
                accepted = await this.whileOpen(() => this.tcp.write(connection, data.subarray(offset, offset + size)), signal);
            }
            finally {
                const unused = size - accepted;
                if (reservedGlobal)
                    this.uploadRateLimiter.refund(unused);
                refund?.(unused);
            }
            offset += accepted;
            if (accepted > 0 && idleTimeoutMs !== undefined) {
                currentDeadline = Math.min(hardDeadline, Date.now() + idleTimeoutMs);
            }
            if (accepted === 0) {
                await this.waitForPeerActivity(peerKey, seq, Math.min(POLL_INTERVAL_MS, Math.max(1, currentDeadline - Date.now())), signal);
            }
        }
        if (offset !== data.byteLength)
            throw new Error('TCP/FIPS write timed out');
    }
    async readExact(connection, size, deadline, signal, peerKey = '', idleTimeoutMs) {
        const chunks = [];
        let received = 0;
        const hardDeadline = idleTimeoutMs !== undefined
            ? Date.now() + Math.max(idleTimeoutMs * 8, this.timeoutMs * 6, 60_000)
            : deadline;
        let currentDeadline = deadline;
        while (received < size && Date.now() < currentDeadline) {
            const seq = this.peerActivitySeq.get(peerKey) ?? 0;
            const chunk = await this.whileOpen(() => this.tcp.read(connection, Math.min(IO_CHUNK_BYTES, size - received)), signal);
            if (chunk.byteLength > 0) {
                chunks.push(chunk);
                received += chunk.byteLength;
                if (idleTimeoutMs !== undefined) {
                    currentDeadline = Math.min(hardDeadline, Date.now() + idleTimeoutMs);
                }
            }
            else {
                if (await this.whileOpen(() => this.tcp.isReadClosed(connection), signal))
                    break;
                await this.waitForPeerActivity(peerKey, seq, Math.min(POLL_INTERVAL_MS, Math.max(1, currentDeadline - Date.now())), signal);
            }
        }
        if (received !== size)
            throw new Error('TCP/FIPS read timed out');
        if (chunks.length === 1)
            return chunks[0];
        const out = new Uint8Array(size);
        let offset = 0;
        for (const chunk of chunks) {
            out.set(chunk, offset);
            offset += chunk.byteLength;
        }
        return out;
    }
}
function isRetryablePeerFailure(error) {
    return error !== undefined
        && !(error instanceof PeerBlobHashMismatch)
        && !(error instanceof AggregateError);
}
class NotifyingEndpoint {
    inner;
    onActivity;
    constructor(inner, onActivity) {
        this.inner = inner;
        this.onActivity = onActivity;
    }
    registerService(port, handler) {
        return this.inner.registerService(port, (context) => {
            const peer = context.peerId ?? context.src;
            const pending = handler(context);
            if (pending && typeof pending.then === 'function') {
                return pending.finally(() => this.onActivity(peer));
            }
            this.onActivity(peer);
            return pending;
        });
    }
    sendDatagram(args) {
        return this.inner.sendDatagram(args);
    }
}
//# sourceMappingURL=tcpBlobTransport.js.map