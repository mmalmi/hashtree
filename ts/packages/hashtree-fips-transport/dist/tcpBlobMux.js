import { State } from '@fips/tcp';
import { sha256 } from '@hashtree/core';
import { bytesEqual } from './tcpBlobWire.js';
export const TCP_BLOB_V2_VERSION = 2;
const V2_CMD_GET = 1;
const V2_CMD_CANCEL = 2;
const V2_FRAME_MISSING = 0;
const V2_FRAME_DATA = 1;
const V2_FRAME_ERROR = 2;
const V2_FLAG_FIN = 1;
export const V2_MAX_CHUNK_BYTES = 32 * 1024;
const V2_RESPONSE_HEADER_BYTES = 12;
const V2_MAX_CONNS_PER_PEER = 4;
const V2_MAX_INFLIGHT_PER_CONN = 32;
const V2_CLIENT_IDLE_MS = 30_000;
const V2_SERVER_IDLE_MS = 45_000;
const POLL_INTERVAL_MS = 25;
export class V2UnsupportedError extends Error {
    constructor() {
        super('TCP/FIPS peer does not support v2 multiplexed blobs');
    }
}
export function encodeV2Get(reqId, hash, htl) {
    const frame = new Uint8Array(40);
    frame[0] = 0x48;
    frame[1] = TCP_BLOB_V2_VERSION;
    frame[2] = V2_CMD_GET;
    frame[3] = htl;
    new DataView(frame.buffer).setUint32(4, reqId >>> 0);
    frame.set(hash, 8);
    return frame;
}
export function encodeV2Cancel(reqId) {
    const frame = new Uint8Array(8);
    frame[0] = 0x48;
    frame[1] = TCP_BLOB_V2_VERSION;
    frame[2] = V2_CMD_CANCEL;
    frame[3] = 0;
    new DataView(frame.buffer).setUint32(4, reqId >>> 0);
    return frame;
}
function encodeV2ResponseHeader(type, flags, reqId, len) {
    const header = new Uint8Array(V2_RESPONSE_HEADER_BYTES);
    header[0] = 0x48;
    header[1] = TCP_BLOB_V2_VERSION;
    header[2] = type;
    header[3] = flags;
    const view = new DataView(header.buffer);
    view.setUint32(4, reqId >>> 0);
    view.setUint32(8, len >>> 0);
    return header;
}
/** One persistent multiplexed v2 client connection to a single peer. */
class V2ClientSession {
    host;
    peer;
    onClosed;
    peerKey;
    connection;
    connecting;
    established = false;
    confirmedV2 = false;
    closed = false;
    lastFrameAt = Date.now();
    nextReqId = 1;
    pending = new Map();
    writeQueue = [];
    writing = false;
    readerStarted = false;
    idleTimer;
    sessionAbort = new AbortController();
    constructor(host, peer, onClosed) {
        this.host = host;
        this.peer = peer;
        this.onClosed = onClosed;
        this.peerKey = host.normalizePeerKey(peer);
    }
    get inFlightCount() {
        return this.pending.size;
    }
    fetch(hash, htl, idleTimeoutMs, signal) {
        if (this.closed)
            return Promise.reject(new Error('TCP/FIPS v2 session is closed'));
        if (this.host.lifetime.aborted)
            return Promise.reject(this.host.lifetime.reason);
        if (signal?.aborted)
            return Promise.reject(signal.reason);
        this.clearIdleTimer();
        const reqId = this.nextReqId;
        this.nextReqId = (this.nextReqId % 0x7fff_ffff) + 1;
        return new Promise((resolve, reject) => {
            const hardDeadline = Date.now() + Math.max(idleTimeoutMs * 8, this.host.defaultTimeoutMs * 6, 60_000);
            const req = {
                reqId, hash, chunks: [], totalBytes: 0, idleTimeoutMs, hardDeadline, signal, resolve, reject,
            };
            const wasIdle = this.pending.size === 0;
            this.pending.set(reqId, req);
            if (wasIdle) {
                this.lastFrameAt = Date.now();
            }
            if (wasIdle && this.established && this.connection !== undefined) {
                this.host.trackOutgoing(this.connection);
                this.host.ensureFallbackTimer();
            }
            this.resetRequestTimer(req);
            if (signal) {
                req.onAbort = () => {
                    const reason = signal.reason instanceof Error ? signal.reason : new Error('TCP/FIPS blob request was cancelled');
                    this.cancelRequest(reqId, reason);
                };
                signal.addEventListener('abort', req.onAbort, { once: true });
            }
            this.ensureConnected(idleTimeoutMs).then(() => {
                if (this.closed || !this.pending.has(reqId))
                    return;
                this.resetRequestTimer(req);
                this.enqueueWrite(encodeV2Get(reqId, hash, htl));
                this.startReaderLoop();
            }, (error) => {
                const err = error instanceof Error ? error : new Error(String(error));
                this.failSession(err, true);
            });
        });
    }
    close(reason = new Error('TCP/FIPS transport is closed'), abortTcp = true) {
        this.failSession(reason, abortTcp);
    }
    clearIdleTimer() {
        if (this.idleTimer !== undefined) {
            clearTimeout(this.idleTimer);
            this.idleTimer = undefined;
        }
    }
    scheduleIdleClose() {
        if (this.closed || this.pending.size > 0 || !this.established)
            return;
        if (this.connection !== undefined) {
            // Idle keep-alive connections do not need fallback polling or RST on transport.close().
            this.host.untrackOutgoing(this.connection);
        }
        this.clearIdleTimer();
        this.idleTimer = setTimeout(() => {
            this.idleTimer = undefined;
            if (!this.closed && this.pending.size === 0) {
                this.failSession(new Error('TCP/FIPS v2 session idle close'), false);
            }
        }, V2_CLIENT_IDLE_MS);
        this.idleTimer.unref?.();
    }
    resetRequestTimer(req) {
        if (req.idleTimer !== undefined)
            clearTimeout(req.idleTimer);
        const remaining = Math.max(1, Math.min(req.idleTimeoutMs, req.hardDeadline - Date.now()));
        req.idleTimer = setTimeout(() => {
            req.idleTimer = undefined;
            if (!this.pending.has(req.reqId))
                return;
            const err = new Error(this.established ? 'TCP/FIPS read timed out' : 'TCP/FIPS connect timed out');
            // If the peer sent zero frames on this TCP stream for the full idle
            // timeout (for example after a browser reload / peer restart), tear down
            // the dead session so retries open a fresh connection instead of reusing it.
            if (!this.established || Date.now() - this.lastFrameAt >= req.idleTimeoutMs) {
                this.failSession(err, true);
                return;
            }
            this.cancelRequest(req.reqId, err);
        }, remaining);
    }
    cancelRequest(reqId, reason) {
        const req = this.takeRequest(reqId);
        if (!req)
            return;
        req.reject(reason);
        if (!this.established && this.pending.size === 0) {
            // Abort an unused handshake immediately so cancelled connects never keep polling.
            this.failSession(reason, true);
            return;
        }
        if (this.established && !this.closed) {
            this.enqueueWrite(encodeV2Cancel(reqId));
            this.scheduleIdleClose();
        }
    }
    takeRequest(reqId) {
        const req = this.pending.get(reqId);
        if (!req)
            return undefined;
        this.pending.delete(reqId);
        if (req.idleTimer !== undefined) {
            clearTimeout(req.idleTimer);
            req.idleTimer = undefined;
        }
        if (req.signal && req.onAbort) {
            req.signal.removeEventListener('abort', req.onAbort);
        }
        return req;
    }
    ensureConnected(connectTimeoutMs) {
        if (this.established && this.connection !== undefined) {
            return Promise.resolve(this.connection);
        }
        if (this.connecting)
            return this.connecting;
        this.connecting = (async () => {
            const id = await this.host.tcp.connect(this.peer);
            if (this.closed || this.host.lifetime.aborted || this.sessionAbort.signal.aborted) {
                void this.host.tcp.abort(id).catch(() => undefined);
                throw this.sessionAbort.signal.reason ?? this.host.lifetime.reason ?? new Error('TCP/FIPS v2 session is closed');
            }
            this.connection = id;
            this.host.trackOutgoing(id);
            this.host.ensureFallbackTimer();
            const deadline = Date.now() + connectTimeoutMs;
            while (Date.now() < deadline) {
                if (this.closed || this.host.lifetime.aborted || this.sessionAbort.signal.aborted) {
                    throw this.sessionAbort.signal.reason ?? this.host.lifetime.reason ?? new Error('TCP/FIPS v2 session is closed');
                }
                const seq = this.host.getPeerActivitySeq(this.peerKey);
                if (await this.host.tcp.state(id) === State.Established) {
                    this.established = true;
                    this.lastFrameAt = Date.now();
                    return id;
                }
                await this.host.waitForPeerActivity(this.peerKey, seq, Math.min(POLL_INTERVAL_MS, Math.max(1, deadline - Date.now())), this.sessionAbort.signal);
            }
            throw new Error('TCP/FIPS connect timed out');
        })();
        return this.connecting;
    }
    enqueueWrite(bytes) {
        if (this.closed)
            return;
        this.writeQueue.push(bytes);
        if (this.writing)
            return;
        this.writing = true;
        void this.drainWrites();
    }
    async drainWrites() {
        try {
            while (!this.closed && this.writeQueue.length > 0 && this.connection !== undefined) {
                const chunk = this.writeQueue.shift();
                const idleMs = Math.max(1_000, this.host.defaultTimeoutMs);
                await this.host.writeAll(this.connection, chunk, Date.now() + idleMs, false, this.sessionAbort.signal, this.peerKey, idleMs);
            }
        }
        catch (error) {
            if (!this.closed) {
                const err = error instanceof Error ? error : new Error(String(error));
                this.failSession(this.established && !this.confirmedV2 ? new V2UnsupportedError() : err, true);
            }
        }
        finally {
            this.writing = false;
        }
    }
    startReaderLoop() {
        if (this.readerStarted || this.closed || this.connection === undefined)
            return;
        this.readerStarted = true;
        void this.runReaderLoop(this.connection);
    }
    async runReaderLoop(connection) {
        try {
            while (!this.closed) {
                if (this.pending.size === 0) {
                    this.scheduleIdleClose();
                    const seq = this.host.getPeerActivitySeq(this.peerKey);
                    const peek = await this.host.tcp.read(connection, 1);
                    if (peek.byteLength === 0) {
                        if (await this.host.tcp.isReadClosed(connection)) {
                            this.failSession(new Error('TCP/FIPS v2 session closed by peer'), false);
                            return;
                        }
                        await this.host.waitForPeerActivity(this.peerKey, seq, V2_CLIENT_IDLE_MS, this.sessionAbort.signal, true);
                        continue;
                    }
                    const rest = await this.host.readExact(connection, V2_RESPONSE_HEADER_BYTES - 1, Date.now() + Math.max(2_000, this.host.defaultTimeoutMs), this.sessionAbort.signal, this.peerKey, Math.max(2_000, this.host.defaultTimeoutMs));
                    const header = new Uint8Array(V2_RESPONSE_HEADER_BYTES);
                    header[0] = peek[0];
                    header.set(rest, 1);
                    await this.handleResponseHeader(connection, header);
                    continue;
                }
                const idleMs = Math.max(2_000, this.host.defaultTimeoutMs);
                const header = await this.host.readExact(connection, V2_RESPONSE_HEADER_BYTES, Date.now() + idleMs, this.sessionAbort.signal, this.peerKey, idleMs);
                await this.handleResponseHeader(connection, header);
            }
        }
        catch (error) {
            if (!this.closed) {
                const err = error instanceof Error ? error : new Error(String(error));
                const treatAsV1Fallback = this.established && !this.confirmedV2 && !(err instanceof V2UnsupportedError);
                this.failSession(treatAsV1Fallback ? new V2UnsupportedError() : err, true);
            }
        }
    }
    async handleResponseHeader(connection, header) {
        if (header[0] !== 0x48 || header[1] !== TCP_BLOB_V2_VERSION) {
            throw this.confirmedV2 ? new Error('invalid TCP/FIPS v2 blob response') : new V2UnsupportedError();
        }
        this.confirmedV2 = true;
        this.lastFrameAt = Date.now();
        const type = header[2];
        const flags = header[3];
        const view = new DataView(header.buffer, header.byteOffset, header.byteLength);
        const reqId = view.getUint32(4);
        const len = view.getUint32(8);
        if (len > V2_MAX_CHUNK_BYTES) {
            throw new Error('TCP/FIPS v2 chunk exceeds frame limit');
        }
        const payload = len > 0
            ? await this.host.readExact(connection, len, Date.now() + Math.max(2_000, this.host.defaultTimeoutMs), this.sessionAbort.signal, this.peerKey, Math.max(2_000, this.host.defaultTimeoutMs))
            : new Uint8Array(0);
        const req = this.pending.get(reqId);
        if (!req) {
            // Request was cancelled locally; discard in-flight frames cleanly.
            return;
        }
        if (type === V2_FRAME_MISSING) {
            this.takeRequest(reqId)?.resolve(null);
            this.scheduleIdleClose();
            return;
        }
        if (type === V2_FRAME_ERROR) {
            this.takeRequest(reqId)?.reject(new Error('TCP/FIPS peer failed to serve blob'));
            this.scheduleIdleClose();
            return;
        }
        if (type !== V2_FRAME_DATA) {
            throw new Error('unsupported TCP/FIPS v2 response frame');
        }
        req.totalBytes += payload.byteLength;
        if (req.totalBytes > this.host.maxBytes) {
            throw new Error('TCP/FIPS blob exceeds size limit');
        }
        if (payload.byteLength > 0) {
            req.chunks.push(payload);
        }
        this.resetRequestTimer(req);
        if ((flags & V2_FLAG_FIN) !== 0) {
            const finished = this.takeRequest(reqId);
            this.scheduleIdleClose();
            void this.finalizeRequest(finished);
        }
    }
    async finalizeRequest(req) {
        try {
            let data;
            if (req.chunks.length === 0) {
                data = new Uint8Array(0);
            }
            else if (req.chunks.length === 1) {
                data = req.chunks[0];
            }
            else {
                data = new Uint8Array(req.totalBytes);
                let offset = 0;
                for (const chunk of req.chunks) {
                    data.set(chunk, offset);
                    offset += chunk.byteLength;
                }
            }
            if (!bytesEqual(await sha256(data), req.hash)) {
                const mismatch = this.host.hashMismatchError();
                this.failSession(mismatch, true);
                req.reject(mismatch);
                return;
            }
            this.host.recordVerifiedDownload?.(this.peerKey, data.byteLength);
            await this.host.cacheFetchedBlob(req.hash, data, req.signal);
            req.resolve(data);
        }
        catch (error) {
            req.reject(error instanceof Error ? error : new Error(String(error)));
        }
    }
    failSession(reason, abortTcp) {
        if (this.closed)
            return;
        this.closed = true;
        this.clearIdleTimer();
        if (!this.sessionAbort.signal.aborted) {
            this.sessionAbort.abort(reason);
        }
        this.writeQueue.length = 0;
        const pending = [...this.pending.values()];
        this.pending.clear();
        for (const req of pending) {
            if (req.idleTimer !== undefined)
                clearTimeout(req.idleTimer);
            if (req.signal && req.onAbort)
                req.signal.removeEventListener('abort', req.onAbort);
            req.reject(reason);
        }
        const conn = this.connection;
        this.connection = undefined;
        if (conn !== undefined) {
            this.host.untrackOutgoing(conn);
            if (!this.host.lifetime.aborted) {
                void (abortTcp ? this.host.tcp.abort(conn) : this.host.tcp.close(conn)).catch(() => undefined);
            }
        }
        this.onClosed(this);
    }
}
export class TcpBlobV2ClientPool {
    host;
    sessionsByPeer = new Map();
    v1OnlyUntil = new Map();
    constructor(host) {
        this.host = host;
    }
    isV1Only(peerKey) {
        const until = this.v1OnlyUntil.get(peerKey);
        if (until === undefined)
            return false;
        if (until <= Date.now()) {
            this.v1OnlyUntil.delete(peerKey);
            return false;
        }
        return true;
    }
    markV1Only(peerKey, ttlMs = 300_000) {
        this.v1OnlyUntil.set(peerKey, Date.now() + ttlMs);
    }
    clearV1Only(peerKey) {
        this.v1OnlyUntil.delete(peerKey);
    }
    closePeerSessions(peer, reason = new Error('TCP/FIPS peer session invalidated')) {
        const peerKey = this.host.normalizePeerKey(peer);
        const sessions = this.sessionsByPeer.get(peerKey);
        if (!sessions || sessions.size === 0)
            return;
        this.sessionsByPeer.delete(peerKey);
        for (const session of [...sessions]) {
            session.close(reason, true);
        }
    }
    async fetch(peer, hash, idleTimeoutMs, htl, signal) {
        const peerKey = this.host.normalizePeerKey(peer);
        if (this.isV1Only(peerKey)) {
            throw new V2UnsupportedError();
        }
        const session = this.pickSession(peer, peerKey);
        return session.fetch(hash, htl, idleTimeoutMs, signal);
    }
    close() {
        const all = [];
        for (const set of this.sessionsByPeer.values()) {
            for (const session of set)
                all.push(session);
        }
        this.sessionsByPeer.clear();
        for (const session of all) {
            session.close(new Error('TCP/FIPS transport is closed'), true);
        }
    }
    pickSession(peer, peerKey) {
        let sessions = this.sessionsByPeer.get(peerKey);
        if (!sessions) {
            sessions = new Set();
            this.sessionsByPeer.set(peerKey, sessions);
        }
        let best;
        for (const session of sessions) {
            if (session.closed)
                continue;
            if (session.inFlightCount >= V2_MAX_INFLIGHT_PER_CONN)
                continue;
            if (!best || session.inFlightCount < best.inFlightCount) {
                best = session;
            }
        }
        // Lazily scale up to MAX_V2_CONNS_PER_PEER when existing sessions are busy so
        // parallel chunk/B-tree bursts multiply aggregate TCP window throughput.
        if (best && (best.inFlightCount === 0 || sessions.size >= V2_MAX_CONNS_PER_PEER)) {
            return best;
        }
        if (sessions.size < V2_MAX_CONNS_PER_PEER) {
            const created = new V2ClientSession(this.host, peer, (closed) => {
                const current = this.sessionsByPeer.get(peerKey);
                if (!current)
                    return;
                current.delete(closed);
                if (current.size === 0)
                    this.sessionsByPeer.delete(peerKey);
            });
            sessions.add(created);
            return created;
        }
        return best;
    }
}
/** Serve a persistent multiplexed v2 connection with fair 32 KiB chunk interleaving. */
export async function serveV2Connection(host, connection, peerId, peerKey, sessionController) {
    const session = new V2ServerSession(host, connection, peerId, peerKey, sessionController);
    await session.run();
}
class V2ServerSession {
    host;
    connection;
    peerId;
    peerKey;
    sessionController;
    activeRequests = new Map();
    cancelledIds = new Set();
    writeQueue = [];
    writerWake = null;
    readerDone = false;
    markedActive = true;
    constructor(host, connection, peerId, peerKey, sessionController) {
        this.host = host;
        this.connection = connection;
        this.peerId = peerId;
        this.peerKey = peerKey;
        this.sessionController = sessionController;
    }
    async run() {
        const writerLoop = this.runWriterLoop().catch((error) => {
            if (!this.sessionController.signal.aborted) {
                this.sessionController.abort(error instanceof Error ? error : new Error(String(error)));
            }
        });
        try {
            await this.runReaderLoop();
        }
        catch {
            // Clean peer EOF or idle timeout terminates the session.
        }
        finally {
            this.readerDone = true;
            for (const controller of this.activeRequests.values()) {
                controller.abort(new Error('TCP/FIPS v2 session closed'));
            }
            this.activeRequests.clear();
            this.notifyWriter();
            await writerLoop;
            if (!this.markedActive) {
                // Restore count so serve()'s finally balances cleanly.
                this.host.setServingActive(1);
                this.markedActive = true;
            }
            if (!this.host.lifetime.aborted) {
                await this.host.tcp.close(this.connection).catch(() => undefined);
            }
        }
    }
    syncActiveState() {
        const shouldBeActive = this.activeRequests.size > 0 || this.writeQueue.length > 0;
        if (shouldBeActive !== this.markedActive) {
            this.markedActive = shouldBeActive;
            this.host.setServingActive(shouldBeActive ? 1 : -1);
        }
    }
    notifyWriter() {
        this.syncActiveState();
        const wake = this.writerWake;
        this.writerWake = null;
        wake?.();
    }
    enqueueJob(job) {
        if (this.sessionController.signal.aborted)
            return;
        this.writeQueue.push(job);
        this.notifyWriter();
    }
    async runWriterLoop() {
        const signal = this.sessionController.signal;
        while (!signal.aborted) {
            if (this.writeQueue.length === 0) {
                this.syncActiveState();
                if (this.readerDone && this.activeRequests.size === 0)
                    break;
                await new Promise((resolve) => {
                    const onAbort = () => {
                        this.writerWake = null;
                        resolve();
                    };
                    this.writerWake = () => {
                        signal.removeEventListener('abort', onAbort);
                        resolve();
                    };
                    signal.addEventListener('abort', onAbort, { once: true });
                });
                continue;
            }
            const job = this.writeQueue.shift();
            if (this.cancelledIds.has(job.reqId)) {
                this.cancelledIds.delete(job.reqId);
                continue;
            }
            await this.writeJobChunk(job);
        }
    }
    async writeJobChunk(job) {
        const idleMs = Math.max(2_000, this.host.defaultTimeoutMs);
        const signal = this.sessionController.signal;
        if (job.kind === 'missing') {
            const frame = encodeV2ResponseHeader(V2_FRAME_MISSING, 0, job.reqId, 0);
            await this.host.writeAll(this.connection, frame, Date.now() + idleMs, true, signal, this.peerKey, idleMs);
            return;
        }
        if (job.kind === 'error') {
            const frame = encodeV2ResponseHeader(V2_FRAME_ERROR, 0, job.reqId, 0);
            await this.host.writeAll(this.connection, frame, Date.now() + idleMs, true, signal, this.peerKey, idleMs);
            return;
        }
        const end = Math.min(job.offset + V2_MAX_CHUNK_BYTES, job.data.byteLength);
        const slice = job.data.subarray(job.offset, end);
        const isFin = end >= job.data.byteLength;
        const frame = new Uint8Array(V2_RESPONSE_HEADER_BYTES + slice.byteLength);
        frame.set(encodeV2ResponseHeader(V2_FRAME_DATA, isFin ? V2_FLAG_FIN : 0, job.reqId, slice.byteLength), 0);
        frame.set(slice, V2_RESPONSE_HEADER_BYTES);
        await this.host.writeAll(this.connection, frame, Date.now() + idleMs, true, signal, this.peerKey, idleMs);
        job.offset = end;
        if (!isFin) {
            // Re-queue to tail so small metadata/B-tree blobs interleave with 0 head-of-line blocking.
            this.writeQueue.push(job);
        }
    }
    async runReaderLoop() {
        const signal = this.sessionController.signal;
        let firstFrame = true;
        while (!signal.aborted) {
            const idleMs = this.activeRequests.size > 0 || this.writeQueue.length > 0
                ? Math.max(this.host.defaultTimeoutMs, 10_000)
                : V2_SERVER_IDLE_MS;
            let cmd;
            let htlOrZero;
            if (firstFrame) {
                firstFrame = false;
                const rest = await this.host.readExact(this.connection, 2, Date.now() + idleMs, signal, this.peerKey, idleMs);
                cmd = rest[0];
                htlOrZero = rest[1];
            }
            else {
                this.syncActiveState();
                const prefix = await readOptionalExact(this.host, this.connection, 4, idleMs, signal, this.peerKey, () => this.activeRequests.size === 0 && this.writeQueue.length === 0);
                if (!prefix)
                    break;
                if (prefix[0] !== 0x48 || prefix[1] !== TCP_BLOB_V2_VERSION) {
                    throw new Error('invalid TCP/FIPS v2 request frame');
                }
                cmd = prefix[2];
                htlOrZero = prefix[3];
            }
            if (cmd === V2_CMD_GET) {
                const body = await this.host.readExact(this.connection, 36, Date.now() + idleMs, signal, this.peerKey, idleMs);
                const reqId = new DataView(body.buffer, body.byteOffset, 4).getUint32(0);
                const hash = body.slice(4);
                if (htlOrZero > 10)
                    throw new Error('TCP/FIPS blob HTL is invalid');
                this.cancelledIds.delete(reqId);
                void this.handleGet(reqId, hash, htlOrZero);
            }
            else if (cmd === V2_CMD_CANCEL) {
                const body = await this.host.readExact(this.connection, 4, Date.now() + idleMs, signal, this.peerKey, idleMs);
                const reqId = new DataView(body.buffer, body.byteOffset, 4).getUint32(0);
                const active = this.activeRequests.get(reqId);
                if (active) {
                    this.cancelledIds.add(reqId);
                    active.abort(new Error('TCP/FIPS v2 request cancelled by peer'));
                }
                else if (this.writeQueue.some((job) => job.reqId === reqId)) {
                    this.cancelledIds.add(reqId);
                }
            }
            else {
                throw new Error('unsupported TCP/FIPS v2 command');
            }
        }
    }
    async handleGet(reqId, hash, htl) {
        if (this.activeRequests.size >= V2_MAX_INFLIGHT_PER_CONN) {
            this.enqueueJob({ reqId, kind: 'error' });
            return;
        }
        const signal = this.sessionController.signal;
        const reqController = new AbortController();
        const onSessionAbort = () => reqController.abort(signal.reason);
        signal.addEventListener('abort', onSessionAbort, { once: true });
        const reqTimeout = setTimeout(() => {
            reqController.abort(new Error('TCP/FIPS serving timed out'));
        }, Math.max(this.host.defaultTimeoutMs, 10_000));
        this.activeRequests.set(reqId, reqController);
        this.syncActiveState();
        let permit = null;
        try {
            if (this.host.acquireInboundPeer) {
                permit = await this.host.acquireInboundPeer(this.peerId, reqController.signal);
                if (reqController.signal.aborted || signal.aborted)
                    return;
                if (!permit) {
                    this.enqueueJob({ reqId, kind: 'error' });
                    return;
                }
            }
            let effectiveHtl = htl;
            if (permit && !permit.allowForwarding && effectiveHtl > 0) {
                effectiveHtl = 0;
                this.host.noteForwardingClamped?.();
            }
            const data = await this.host.serveBlob(hash, this.peerId, reqController.signal, effectiveHtl);
            if (reqController.signal.aborted || signal.aborted)
                return;
            if (data === null) {
                this.enqueueJob({ reqId, kind: 'missing' });
                return;
            }
            if (data.byteLength > this.host.maxBytes || !bytesEqual(await sha256(data), hash)) {
                this.enqueueJob({ reqId, kind: 'error' });
                return;
            }
            if (reqController.signal.aborted || signal.aborted)
                return;
            this.enqueueJob({ reqId, kind: 'data', data, offset: 0 });
        }
        catch {
            if (!reqController.signal.aborted && !signal.aborted) {
                this.enqueueJob({ reqId, kind: 'error' });
            }
        }
        finally {
            permit?.release();
            clearTimeout(reqTimeout);
            signal.removeEventListener('abort', onSessionAbort);
            this.activeRequests.delete(reqId);
            this.notifyWriter();
        }
    }
}
async function readOptionalExact(host, connection, size, idleTimeoutMs, signal, peerKey, isIdle) {
    const chunks = [];
    let received = 0;
    let deadline = Date.now() + idleTimeoutMs;
    while (received < size && Date.now() < deadline) {
        signal.throwIfAborted();
        host.lifetime.throwIfAborted();
        const seq = host.getPeerActivitySeq(peerKey);
        const chunk = await host.tcp.read(connection, size - received);
        if (chunk.byteLength > 0) {
            chunks.push(chunk);
            received += chunk.byteLength;
            deadline = Date.now() + idleTimeoutMs;
        }
        else {
            if (await host.tcp.isReadClosed(connection)) {
                return null;
            }
            const idle = received === 0 && isIdle();
            const remaining = Math.max(1, deadline - Date.now());
            await host.waitForPeerActivity(peerKey, seq, idle ? remaining : Math.min(POLL_INTERVAL_MS, remaining), signal, idle);
        }
    }
    if (received !== size)
        return null;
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
//# sourceMappingURL=tcpBlobMux.js.map