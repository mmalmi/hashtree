import { UploadRateLimiter } from './uploadRateLimiter.js';
import { FipsTcpEndpoint, State, } from '@fips/tcp';
import { BLOB_DEFAULT_HTL, BLOB_MAX_HTL, sha256, } from '@hashtree/core';
export const TCP_BLOB_SERVICE_PORT = 39_018;
export const TCP_BLOB_MAGIC = 0x48;
export const TCP_BLOB_VERSION = 1;
export const TCP_BLOB_DEFAULT_HTL = BLOB_DEFAULT_HTL;
export const TCP_BLOB_MAX_HTL = BLOB_MAX_HTL;
const GET = 1;
const MISSING = 0;
const FOUND = 1;
const HEADER_BYTES = 7;
const REQUEST_BYTES = 36;
const IO_CHUNK_BYTES = 64 * 1024;
const POLL_INTERVAL_MS = 25;
const CORRUPT_PEER_COOLDOWN_MS = 30_000;
const MAX_COOLED_PEERS = 256;
export const TCP_BLOB_MAX_BYTES = 16 * 1024 * 1024;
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
    waiterCount = 0;
    lifetime = new AbortController();
    outgoing = new Set();
    closing;
    get closed() { return this.lifetime.signal.aborted; }
    serving = new Set();
    corruptPeers = new Map();
    uploadRateLimiter;
    constructor(options) {
        this.options = options;
        this.timeoutMs = options.timeoutMs ?? 5_500;
        this.uploadRateLimiter = new UploadRateLimiter({ bytesPerSecond: options.getUploadLimitBytesPerSecond?.() });
        const notifying = new NotifyingEndpoint(options.endpoint, (peer) => this.onPeerActivity(peer));
        this.tcp = new FipsTcpEndpoint(notifying, TCP_BLOB_SERVICE_PORT, {
            sendBuffer: 1024 * 1024,
            receiveBuffer: 0xffff,
        });
    }
    async get(hash, peerIds, htl = TCP_BLOB_DEFAULT_HTL, signal) {
        this.lifetime.signal.throwIfAborted();
        signal?.throwIfAborted();
        checkHtl(htl);
        const local = await this.whileOpen(() => this.verifiedGet(hash), signal);
        if (local)
            return local;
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
    close() {
        if (this.closing)
            return this.closing;
        const reason = new Error('TCP/FIPS transport is closed');
        this.lifetime.abort(reason);
        for (const controller of this.serving)
            controller.abort(reason);
        if (this.fallbackTimer !== undefined) {
            clearTimeout(this.fallbackTimer);
            this.fallbackTimer = undefined;
        }
        this.wakeWaiters();
        this.closing = Promise.all([...this.outgoing].map((connection) => (this.tcp.abort(connection).catch(() => undefined)))).then(() => this.tcp.dispose());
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
    async fetchFromPeer(peer, hash, attemptTimeoutMs, htl, signal) {
        const deadline = Date.now() + attemptTimeoutMs;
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
            await this.writeAll(connection, request, deadline, false, signal, peerKey);
            const header = await this.readExact(connection, HEADER_BYTES, deadline, signal, peerKey);
            const response = decodeTcpBlobResponseHeader(header);
            if (!response.found) {
                completed = true;
                return null;
            }
            const data = await this.readExact(connection, response.size, deadline, signal, peerKey);
            if (!bytesEqual(await this.whileOpen(() => sha256(data), signal), hash))
                throw new PeerBlobHashMismatch();
            await this.whileOpen(() => this.options.localStore.put(hash, data.slice()).catch(() => false), signal);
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
        this.wakePeerWaiters(key);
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
        return this.outgoing.size > 0 || this.serving.size > 0 || this.waiterCount > 0;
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
        const deadline = Date.now() + this.timeoutMs;
        const controller = new AbortController();
        this.serving.add(controller);
        this.ensureFallbackTimer();
        const timeout = setTimeout(() => controller.abort(new Error('TCP/FIPS serving timed out')), this.timeoutMs);
        try {
            const request = await this.readExact(connection, REQUEST_BYTES, deadline, undefined, peerKey);
            const { hash, htl } = decodeTcpBlobRequest(request);
            if (this.closed)
                controller.abort(new Error('TCP/FIPS transport is closed'));
            controller.signal.throwIfAborted();
            const data = await withAbort(this.options.serveBlob
                ? this.options.serveBlob(hash, peerId, controller.signal, htl)
                : this.options.localStore.get(hash), controller.signal);
            if (data && !bytesEqual(await sha256(data), hash))
                throw new Error('local blob hash mismatch');
            const header = encodeTcpBlobResponseHeader(Boolean(data), data?.byteLength ?? 0);
            await this.writeAll(connection, header, deadline, true, controller.signal, peerKey);
            if (data)
                await this.writeAll(connection, data, deadline, true, controller.signal, peerKey);
            await this.tcp.close(connection).catch(() => undefined);
        }
        finally {
            clearTimeout(timeout);
            this.serving.delete(controller);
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
    waitForPeerActivity(peerKey, sinceSeq, maxMs, signal) {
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
                this.waiterCount = Math.max(0, this.waiterCount - 1);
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
            let set = this.waitersByPeer.get(peerKey);
            if (!set) {
                set = new Set();
                this.waitersByPeer.set(peerKey, set);
            }
            set.add(wake);
            this.waiterCount += 1;
            this.ensureFallbackTimer();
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
    async writeAll(connection, data, deadline, response = false, signal, peerKey = '') {
        let offset = 0;
        while (offset < data.byteLength && Date.now() < deadline) {
            this.lifetime.signal.throwIfAborted();
            signal?.throwIfAborted();
            const limited = response && this.options.getUploadLimitBytesPerSecond !== undefined;
            if (limited)
                this.uploadRateLimiter.setBytesPerSecond(this.options.getUploadLimitBytesPerSecond());
            const capacity = limited ? this.uploadRateLimiter.getBytesPerSecond() : null;
            const end = Math.min(offset + Math.min(IO_CHUNK_BYTES, capacity || IO_CHUNK_BYTES), data.byteLength);
            const size = end - offset;
            if (limited) {
                const reservation = this.uploadRateLimiter.reserve(size);
                if (!reservation.allowed) {
                    await sleep(Math.min(reservation.delayMs, POLL_INTERVAL_MS, Math.max(1, deadline - Date.now())), this.lifetime.signal, signal);
                    continue;
                }
            }
            const seq = this.peerActivitySeq.get(peerKey) ?? 0;
            let accepted = 0;
            try {
                accepted = await this.whileOpen(() => this.tcp.write(connection, data.subarray(offset, end)), signal);
            }
            finally {
                if (limited)
                    this.uploadRateLimiter.refund(size - accepted);
            }
            offset += accepted;
            if (accepted === 0) {
                await this.waitForPeerActivity(peerKey, seq, Math.min(POLL_INTERVAL_MS, Math.max(1, deadline - Date.now())), signal);
            }
        }
        if (offset !== data.byteLength)
            throw new Error('TCP/FIPS write timed out');
    }
    async readExact(connection, size, deadline, signal, peerKey = '') {
        const chunks = [];
        let received = 0;
        while (received < size && Date.now() < deadline) {
            const seq = this.peerActivitySeq.get(peerKey) ?? 0;
            const chunk = await this.whileOpen(() => this.tcp.read(connection, Math.min(IO_CHUNK_BYTES, size - received)), signal);
            if (chunk.byteLength > 0) {
                chunks.push(chunk);
                received += chunk.byteLength;
            }
            else {
                if (await this.whileOpen(() => this.tcp.isReadClosed(connection), signal))
                    break;
                await this.waitForPeerActivity(peerKey, seq, Math.min(POLL_INTERVAL_MS, Math.max(1, deadline - Date.now())), signal);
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
export function encodeTcpBlobRequest(hash, htl = TCP_BLOB_DEFAULT_HTL) {
    if (hash.byteLength !== 32)
        throw new Error('TCP/FIPS blob hash must be 32 bytes');
    checkHtl(htl);
    const request = new Uint8Array(REQUEST_BYTES);
    request.set([TCP_BLOB_MAGIC, TCP_BLOB_VERSION, GET, htl]);
    request.set(hash, 4);
    return request;
}
export function decodeTcpBlobRequest(request) {
    if (request.byteLength !== REQUEST_BYTES
        || request[0] !== TCP_BLOB_MAGIC
        || request[1] !== TCP_BLOB_VERSION
        || request[2] !== GET) {
        throw new Error('invalid TCP/FIPS blob request');
    }
    const htl = request[3];
    checkHtl(htl);
    return { hash: request.slice(4), htl };
}
export function encodeTcpBlobResponseHeader(found, size) {
    if (!Number.isInteger(size) || size < 0 || size > TCP_BLOB_MAX_BYTES) {
        throw new Error('TCP/FIPS blob response size is invalid');
    }
    if (!found && size !== 0)
        throw new Error('missing TCP/FIPS blob response has non-zero size');
    const header = new Uint8Array(HEADER_BYTES);
    header.set([TCP_BLOB_MAGIC, TCP_BLOB_VERSION, found ? FOUND : MISSING]);
    new DataView(header.buffer).setUint32(3, size);
    return header;
}
export function decodeTcpBlobResponseHeader(header) {
    if (header.byteLength !== HEADER_BYTES
        || header[0] !== TCP_BLOB_MAGIC
        || header[1] !== TCP_BLOB_VERSION) {
        throw new Error('invalid TCP/FIPS blob response');
    }
    const status = header[2];
    const size = new DataView(header.buffer, header.byteOffset + 3, 4).getUint32(0);
    if (status === MISSING) {
        if (size !== 0)
            throw new Error('missing TCP/FIPS blob response has non-zero size');
        return { found: false, size };
    }
    if (status !== FOUND)
        throw new Error('unsupported TCP/FIPS blob response status');
    if (size > TCP_BLOB_MAX_BYTES)
        throw new Error('TCP/FIPS blob exceeds size limit');
    return { found: true, size };
}
function isRetryablePeerFailure(error) {
    return error !== undefined
        && !(error instanceof PeerBlobHashMismatch)
        && !(error instanceof AggregateError);
}
function bytesEqual(left, right) {
    if (left.byteLength !== right.byteLength)
        return false;
    return left.every((byte, index) => byte === right[index]);
}
function checkHtl(htl) {
    if (!Number.isInteger(htl) || htl < 0 || htl > TCP_BLOB_MAX_HTL) {
        throw new Error('TCP/FIPS blob HTL is invalid');
    }
}
function sleep(ms, signal, secondary) {
    return new Promise((resolve, reject) => {
        signal.throwIfAborted();
        secondary?.throwIfAborted();
        const cleanup = () => {
            clearTimeout(timer);
            signal.removeEventListener('abort', abort);
            secondary?.removeEventListener('abort', abort);
        };
        const abort = () => {
            cleanup();
            reject(signal.aborted ? signal.reason : secondary.reason);
        };
        const timer = setTimeout(() => {
            cleanup();
            resolve();
        }, ms);
        signal.addEventListener('abort', abort, { once: true });
        secondary?.addEventListener('abort', abort, { once: true });
    });
}
function withAbort(pending, signal, secondary) {
    return new Promise((resolve, reject) => {
        if (signal.aborted) {
            reject(signal.reason);
            return;
        }
        if (secondary?.aborted) {
            reject(secondary.reason);
            return;
        }
        const cleanup = () => {
            signal.removeEventListener('abort', onPrimary);
            secondary?.removeEventListener('abort', onSecondary);
        };
        const onPrimary = () => { cleanup(); reject(signal.reason); };
        const onSecondary = () => { cleanup(); reject(secondary.reason); };
        signal.addEventListener('abort', onPrimary, { once: true });
        secondary?.addEventListener('abort', onSecondary, { once: true });
        pending.then((value) => {
            cleanup();
            resolve(value);
        }, (error) => {
            cleanup();
            reject(error);
        });
    });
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
function normalizePeerKey(peer) {
    const trimmed = peer.trim().toLowerCase();
    if (trimmed.length === 66 && (trimmed.startsWith('02') || trimmed.startsWith('03'))) {
        return trimmed.slice(2);
    }
    return trimmed;
}
function combineSignals(primary, secondary) {
    if (typeof AbortSignal.any === 'function')
        return AbortSignal.any([primary, secondary]);
    const controller = new AbortController();
    const forward = (source) => {
        if (!controller.signal.aborted)
            controller.abort(source.reason);
    };
    if (primary.aborted)
        forward(primary);
    else if (secondary.aborted)
        forward(secondary);
    else {
        primary.addEventListener('abort', () => forward(primary), { once: true });
        secondary.addEventListener('abort', () => forward(secondary), { once: true });
    }
    return controller.signal;
}
//# sourceMappingURL=tcpBlobTransport.js.map