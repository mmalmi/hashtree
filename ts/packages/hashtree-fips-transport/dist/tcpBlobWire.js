import { BLOB_DEFAULT_HTL, BLOB_MAX_HTL } from '@hashtree/core';
export const TCP_BLOB_SERVICE_PORT = 39_018;
export const TCP_BLOB_MAGIC = 0x48;
export const TCP_BLOB_VERSION = 1;
export const TCP_BLOB_DEFAULT_HTL = BLOB_DEFAULT_HTL;
export const TCP_BLOB_MAX_HTL = BLOB_MAX_HTL;
export const TCP_BLOB_MAX_BYTES = 16 * 1024 * 1024;
export const HEADER_BYTES = 7;
export const REQUEST_BYTES = 36;
const GET = 1;
const MISSING = 0;
const FOUND = 1;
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
export function bytesEqual(left, right) {
    if (left.byteLength !== right.byteLength)
        return false;
    for (let i = 0; i < left.byteLength; i += 1) {
        if (left[i] !== right[i])
            return false;
    }
    return true;
}
export function checkHtl(htl) {
    if (!Number.isInteger(htl) || htl < 0 || htl > TCP_BLOB_MAX_HTL) {
        throw new Error('TCP/FIPS blob HTL is invalid');
    }
}
export function sleep(ms, signal, secondary) {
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
export function withAbort(pending, signal, secondary) {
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
export function normalizePeerKey(peer) {
    const trimmed = peer.trim().toLowerCase();
    if (trimmed.length === 66 && (trimmed.startsWith('02') || trimmed.startsWith('03'))) {
        return trimmed.slice(2);
    }
    return trimmed;
}
export function randomIsnSeed() {
    if (typeof globalThis.crypto?.getRandomValues === 'function') {
        const bytes = new Uint32Array(2);
        globalThis.crypto.getRandomValues(bytes);
        const seed = (BigInt(bytes[0]) << 32n) | BigInt(bytes[1]);
        if (seed > 0n)
            return seed;
    }
    const fallback = (BigInt(Date.now()) << 16n) | BigInt(Math.floor(Math.random() * 0xffff) + 1);
    return fallback > 0n ? fallback : 1n;
}
export function combineSignals(primary, secondary) {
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
//# sourceMappingURL=tcpBlobWire.js.map