/// <reference lib="webworker" />
import { BLOB_NO_RESULT, HashTree, StoreBlobRoute, blobReplyFromNullable, fromHex, nhashDecode, nhashEncode, toHex, } from '@hashtree/core';
import { BlobRouter } from '@hashtree/mesh';
import { IdbBlobStorage } from './capabilities/idbStorage.js';
import { BlossomTransport, DEFAULT_BLOSSOM_SERVERS } from './capabilities/blossomTransport.js';
import { probeConnectivity } from './capabilities/connectivity.js';
import { resolveRootPathFromRelays, watchRootPathFromRelays } from './capabilities/rootResolver.js';
import { clearMemoryCache, initTreeRootCache } from './relay/treeRootCache.js';
import { assertEncryptedUploadCid, markEncryptedHashes, shouldServeHashToPeer } from './privacyGuards.js';
import { getEncryptedFileSize } from './encryptedFileSize.js';
import { isTransientMediaReadError, MEDIA_READ_RETRY_DELAYS_MS, readFileStreamWithRetries, waitForMediaRetry } from './mediaReadRetry.js';
import { streamFileRangeChunks } from './mediaStreaming.js';
import { parseHttpByteRange } from './httpRange.js';
import { cloneTransferableBytes } from './transferableBytes.js';
import { InFlightReads } from './inFlightReads.js';
import { P2PBridge } from './p2pBridge.js';
import { P2PPeerRoutes } from './p2pPeerRoutes.js';
const DEFAULT_STORE_NAME = 'hashtree-worker';
const DEFAULT_STORAGE_MAX_BYTES = 1024 * 1024 * 1024;
const DEFAULT_CONNECTIVITY_PROBE_INTERVAL_MS = 20_000;
const P2P_FETCH_TIMEOUT_MS = 20_000;
const P2P_PEER_LIST_TIMEOUT_MS = 5_000;
const RAW_BLOCK_UPLOAD_CONCURRENCY = 6;
const ROUTE_HEDGE_DELAY_MS = 120;
const ROUTE_INITIAL_COOLDOWN_MS = 500;
const ROUTE_MAX_COOLDOWN_MS = 30_000;
let endpoint = null;
let endpointListener = null;
let storage = null;
let blossom = null;
let blobRouter = null;
let routedStore = null;
let tree = null;
let mediaTree = null;
let nostrRelays = [];
let probeInterval = null;
let probeIntervalMs = DEFAULT_CONNECTIVITY_PROBE_INTERVAL_MS;
let rootWatchCounter = 0;
let diagnosticsEnabled = false;
let diagnosticsMirrorToConsole = false;
const p2pBridge = new P2PBridge({
    respond: (message) => respond(message),
    peerListTimeoutMs: P2P_PEER_LIST_TIMEOUT_MS,
});
const p2pPeerRoutes = new P2PPeerRoutes(p2pBridge);
const peerShareableHashes = new Set();
const activeRootWatches = new Map();
let putBlobStreamCounter = 0;
const activePutBlobStreams = new Map();
let typedArraySetDebugInstalled = false;
const MEDIA_CHUNK_SIZE = 256 * 1024;
// Keep startup-at-zero aligned with videoChunker's first chunk so the browser
// does not immediately refetch the same encrypted media block.
const STARTUP_OPEN_ENDED_RANGE_WINDOW_BYTES = 256 * 1024;
// After a seek, browsers typically ask for an open-ended range from a nonzero
// offset and expect a substantially larger contiguous window than startup.
const SEEK_OPEN_ENDED_RANGE_WINDOW_BYTES = 8 * 1024 * 1024;
const MEDIA_STREAM_PREFETCH = 4;
const BLOB_READ_TIMEOUT_MS = P2P_FETCH_TIMEOUT_MS;
const MEDIA_PATH_RESOLUTION_RETRY_DELAYS_MS = [100, 300, 900];
const PEER_SHARED_READ_SOURCE_IDS = ['blossom'];
function getErrorMessage(err) {
    return err instanceof Error ? err.message : String(err);
}
function installTypedArraySetDebugHook() {
    if (typedArraySetDebugInstalled) {
        return;
    }
    const originalSet = Uint8Array.prototype.set;
    Uint8Array.prototype.set = function patchedTypedArraySet(source, offset) {
        try {
            return originalSet.call(this, source, offset);
        }
        catch (error) {
            emitDiagnostic('error', 'typed-array', 'set-failed', getErrorMessage(error), {
                targetLength: typeof this?.length === 'number' ? this.length : null,
                sourceLength: typeof source?.length === 'number' ? source.length : null,
                offset: typeof offset === 'number' ? offset : 0,
                stack: new Error().stack ?? null,
            });
            throw error;
        }
    };
    typedArraySetDebugInstalled = true;
}
function isOpenEndedHttpByteRange(rangeHeader) {
    if (!rangeHeader) {
        return false;
    }
    return /^bytes=\d+-$/i.test(rangeHeader.trim());
}
function shouldSendMediaHeadersBeforeFirstChunk(mimeType) {
    const normalized = `${mimeType ?? ''}`.trim().toLowerCase();
    return normalized.startsWith('audio/') || normalized.startsWith('video/');
}
async function readNextNonEmptyMediaChunk(iterator) {
    while (true) {
        const next = await iterator.next();
        if (next.done) {
            return null;
        }
        if (next.value.byteLength > 0) {
            return next.value;
        }
    }
}
async function readStartupMediaRangeWithRetries(tree, cid, start, endExclusive) {
    let lastError = null;
    for (let attempt = 0; attempt <= MEDIA_READ_RETRY_DELAYS_MS.length; attempt += 1) {
        try {
            const range = await tree.readFileRange(cid, start, endExclusive);
            if (!range) {
                throw new Error('File not found');
            }
            return range;
        }
        catch (error) {
            lastError = error;
            if (!isTransientMediaReadError(error) || attempt >= MEDIA_READ_RETRY_DELAYS_MS.length) {
                throw error;
            }
            await waitForMediaRetry(MEDIA_READ_RETRY_DELAYS_MS[attempt] ?? 0);
        }
    }
    throw lastError instanceof Error ? lastError : new Error(getErrorMessage(lastError));
}
function getOpenEndedRangeWindowBytes(start) {
    return start <= 0
        ? STARTUP_OPEN_ENDED_RANGE_WINDOW_BYTES
        : SEEK_OPEN_ENDED_RANGE_WINDOW_BYTES;
}
async function resolveMediaPathWithRetries(tree, rootCid, requestedPath, requestId) {
    let resolved = await tree.resolvePath(rootCid, requestedPath);
    if (resolved) {
        return resolved;
    }
    for (let attempt = 0; attempt < MEDIA_PATH_RESOLUTION_RETRY_DELAYS_MS.length; attempt += 1) {
        const delayMs = MEDIA_PATH_RESOLUTION_RETRY_DELAYS_MS[attempt] ?? 0;
        emitDiagnostic('debug', 'media', 'path-resolve-retry', 'Retrying media path resolution after a transient directory miss', {
            requestId,
            path: requestedPath,
            attempt: attempt + 1,
            delayMs,
        });
        await waitForMediaRetry(delayMs);
        resolved = await tree.resolvePath(rootCid, requestedPath);
        if (resolved) {
            return resolved;
        }
    }
    return null;
}
async function detectMediaDirectoryWithRetries(tree, rootCid, requestedPath, requestId) {
    let rootIsDirectory = await tree.isDirectory(rootCid);
    if (rootIsDirectory) {
        return true;
    }
    for (let attempt = 0; attempt < MEDIA_PATH_RESOLUTION_RETRY_DELAYS_MS.length; attempt += 1) {
        const delayMs = MEDIA_PATH_RESOLUTION_RETRY_DELAYS_MS[attempt] ?? 0;
        emitDiagnostic('debug', 'media', 'path-root-kind-retry', 'Retrying media root kind detection after a transient miss', {
            requestId,
            path: requestedPath,
            attempt: attempt + 1,
            delayMs,
        });
        await waitForMediaRetry(delayMs);
        rootIsDirectory = await tree.isDirectory(rootCid);
        if (rootIsDirectory) {
            return true;
        }
    }
    return false;
}
const EMPTY_BLOSSOM_BANDWIDTH = {
    totalBytesSent: 0,
    totalBytesReceived: 0,
    updatedAt: 0,
    servers: [],
};
let blossomBandwidth = { ...EMPTY_BLOSSOM_BANDWIDTH };
function respond(message, transfer) {
    if (transfer && transfer.length > 0) {
        endpoint?.postMessage(message, transfer);
        return;
    }
    endpoint?.postMessage(message);
}
function emitDiagnostic(level, scope, code, message, data) {
    if (!diagnosticsEnabled && !diagnosticsMirrorToConsole) {
        return;
    }
    const event = {
        scope,
        code,
        level,
        message,
        timestamp: Date.now(),
        data,
    };
    if (diagnosticsEnabled) {
        respond({ type: 'diagnostic', event });
    }
    if (diagnosticsMirrorToConsole) {
        const prefix = `[HashtreeWorker:${scope}:${code}] ${message}`;
        if (level === 'error') {
            console.error(prefix, data ?? {});
            return;
        }
        if (level === 'warn') {
            console.warn(prefix, data ?? {});
            return;
        }
        console.log(prefix, data ?? {});
    }
}
function publishBlossomBandwidth(stats) {
    blossomBandwidth = {
        totalBytesSent: stats.totalBytesSent,
        totalBytesReceived: stats.totalBytesReceived,
        updatedAt: stats.updatedAt,
        servers: stats.servers.map(server => ({
            url: server.url,
            bytesSent: server.bytesSent,
            bytesReceived: server.bytesReceived,
        })),
    };
    respond({
        type: 'blossomBandwidth',
        stats: blossomBandwidth,
    });
}
const pendingDownloadedPersistBatches = new WeakMap();
async function persistSingleDownloadedBlob(targetStorage, hashHex, data) {
    try {
        await targetStorage.putByHashTrusted(hashHex, data);
        await authorizePeerSharing([hashHex], targetStorage);
    }
    catch (error) {
        emitDiagnostic('warn', 'storage', 'blob-cache-write-failed', 'Could not persist downloaded blob', {
            error: getErrorMessage(error),
        });
    }
}
/**
 * Coalesce concurrent verified downloads resolving in the same microtask (e.g.
 * from a single `/blob/batch` HTTP response) into one bulk IndexedDB put and
 * one bulk peer-share authorization transaction, while awaiting completion
 * before returning so durability and peer-serving invariants stay synchronous.
 */
function persistDownloadedBlob(targetStorage, hashHex, data) {
    let batch = pendingDownloadedPersistBatches.get(targetStorage);
    if (!batch) {
        const items = new Map();
        const promise = Promise.resolve().then(async () => {
            pendingDownloadedPersistBatches.delete(targetStorage);
            const entries = Array.from(items, ([entryHashHex, entryData]) => ({
                hashHex: entryHashHex,
                data: entryData,
            }));
            if (entries.length === 0) {
                return;
            }
            if (entries.length === 1) {
                await persistSingleDownloadedBlob(targetStorage, entries[0].hashHex, entries[0].data);
                return;
            }
            try {
                await targetStorage.putManyByHashTrusted(entries);
                await authorizePeerSharing(entries.map((entry) => entry.hashHex), targetStorage);
            }
            catch {
                for (const entry of entries) {
                    await persistSingleDownloadedBlob(targetStorage, entry.hashHex, entry.data);
                }
            }
        });
        batch = { items, promise };
        pendingDownloadedPersistBatches.set(targetStorage, batch);
    }
    batch.items.set(hashHex, data);
    return batch.promise;
}
function resetState() {
    if (probeInterval) {
        clearInterval(probeInterval);
        probeInterval = null;
    }
    for (const watch of activeRootWatches.values()) {
        void Promise.resolve(watch.close()).catch(() => undefined);
    }
    activeRootWatches.clear();
    storage?.close();
    storage = null;
    blossom = null;
    blobRouter = null;
    routedStore = null;
    tree = null;
    mediaTree = null;
    p2pPeerRoutes.setEnabled(false);
    peerShareableHashes.clear();
    activePutBlobStreams.clear();
    clearMemoryCache();
    blossomBandwidth = { ...EMPTY_BLOSSOM_BANDWIDTH };
    nostrRelays = [];
    diagnosticsEnabled = false;
    diagnosticsMirrorToConsole = false;
}
async function markEncryptedTreeHashesAsPeerShareable(id) {
    if (!tree || !storage)
        return;
    const hashes = [];
    for await (const block of tree.walkBlocks(id)) {
        hashes.push(toHex(block.hash));
    }
    await authorizePeerSharing(hashes);
}
async function authorizePeerSharing(hashes, targetStorage = storage) {
    if (!targetStorage)
        throw new Error('Worker storage not initialized');
    await targetStorage.authorizePeerSharing(hashes);
    if (targetStorage === storage)
        markEncryptedHashes(hashes, peerShareableHashes);
}
async function emitConnectivityUpdate() {
    if (!blossom)
        return;
    const state = await probeConnectivity(blossom.getServers());
    respond({ type: 'connectivityUpdate', state });
}
function startConnectivityProbeLoop() {
    if (probeInterval) {
        clearInterval(probeInterval);
        probeInterval = null;
    }
    if (!blossom || blossom.getServers().length === 0)
        return;
    probeInterval = setInterval(() => {
        void emitConnectivityUpdate();
    }, probeIntervalMs);
}
function nextRootWatchId() {
    rootWatchCounter += 1;
    return `root_${Date.now()}_${rootWatchCounter}`;
}
function setP2PProviderEnabled(enabled, peerListSupported = true, aggregateRouting = !peerListSupported) {
    p2pPeerRoutes.setEnabled(enabled, peerListSupported, aggregateRouting);
}
function toBlobSource(sourceId) {
    return sourceId === 'idb'
        ? 'idb'
        : sourceId === 'blossom' || sourceId.startsWith('blossom:')
            ? 'blossom'
            : 'p2p';
}
const sharedBlobLoads = new WeakMap();
/**
 * Concurrent loads of one hash with identical read options share a single
 * router search. Loads with different source selections stay separate, so a
 * restricted read never receives bytes found through a broader one.
 */
function loadBlobData(hashHex, options = {}) {
    const router = blobRouter;
    if (!router)
        return Promise.resolve(null);
    let loads = sharedBlobLoads.get(router);
    if (!loads) {
        loads = new InFlightReads((loaded) => loaded && { ...loaded, data: loaded.data.slice() });
        sharedBlobLoads.set(router, loads);
    }
    const key = JSON.stringify([
        hashHex,
        options.skipPrimary === true,
        options.htl ?? null,
        options.sourceIds ?? null,
    ]);
    return loads.read(key, () => loadRoutedBlobData(router, hashHex, options));
}
async function loadRoutedBlobData(router, hashHex, options) {
    const targetStorage = storage;
    const result = await router.getDetailed(fromHex(hashHex), toRouterOptions(options));
    if (!result) {
        emitDiagnostic('debug', 'mesh', 'blob-load-miss', 'Blob was not available from any source', {
            hashHex: hashHex.slice(0, 16),
            skipPrimary: options.skipPrimary === true,
        });
        return null;
    }
    const source = toBlobSource(result.routeId);
    // The router verified these raw bytes against the requested hash.
    if (source !== 'idb' && targetStorage) {
        await persistDownloadedBlob(targetStorage, hashHex, result.data);
    }
    emitDiagnostic('debug', 'mesh', 'blob-load-hit', 'Loaded blob through the blob router', {
        hashHex: hashHex.slice(0, 16),
        source,
        bytes: result.data.byteLength,
        skipPrimary: options.skipPrimary === true,
    });
    return { data: result.data, source, sourceId: result.routeId };
}
async function hasBlobData(hashHex, options = {}) {
    if (!options.skipPrimary && storage) {
        const size = typeof storage.sizeOf === 'function'
            ? await storage.sizeOf(hashHex)
            : (await storage.get(hashHex))?.byteLength ?? null;
        if (size !== null) {
            return { available: true, size, source: 'idb' };
        }
    }
    const sourceIds = options.sourceIds;
    const allowsBlossom = !sourceIds || sourceIds.some((sourceId) => (sourceId === 'blossom' || sourceId.startsWith('blossom:')));
    const blossomStat = allowsBlossom && blossom ? await blossom.stat(hashHex) : null;
    if (blossomStat) {
        return {
            available: true,
            size: blossomStat.size ?? undefined,
            source: 'blossom',
        };
    }
    return { available: false };
}
async function loadPeerBlobData(hashHex, sourceIds) {
    const readSourceIds = sourceIds
        ? PEER_SHARED_READ_SOURCE_IDS.filter((sourceId) => sourceIds.includes(sourceId))
        : PEER_SHARED_READ_SOURCE_IDS;
    const trustedHash = shouldServeHashToPeer(hashHex, peerShareableHashes);
    const loaded = await loadBlobData(hashHex, trustedHash ? { sourceIds } : { sourceIds: readSourceIds });
    if (!loaded) {
        return null;
    }
    if (trustedHash || loaded.sourceId !== 'idb') {
        return loaded;
    }
    const readSourceResult = await loadBlobData(hashHex, {
        skipPrimary: true,
        sourceIds: readSourceIds,
    });
    if (readSourceResult) {
        emitDiagnostic('debug', 'mesh', 'peer-blob-share-enabled', 'Allowing peer blob after verifying it is reachable from a read source', {
            hashHex: hashHex.slice(0, 16),
            source: readSourceResult.source,
        });
        return {
            ...loaded,
            source: readSourceResult.source,
            sourceId: readSourceResult.sourceId,
        };
    }
    emitDiagnostic('warn', 'mesh', 'peer-blob-share-denied', 'Refusing peer blob that is only available from local encrypted cache', {
        hashHex: hashHex.slice(0, 16),
    });
    return null;
}
function createStorageStore() {
    return {
        put: async (hash, data) => {
            if (!storage)
                throw new Error('Worker storage not initialized');
            await storage.putByHashTrusted(toHex(hash), data);
            return true;
        },
        get: async (hash) => {
            if (!storage) {
                return null;
            }
            return storage.get(toHex(hash));
        },
        has: async (hash) => {
            if (!storage)
                return false;
            return storage.has(toHex(hash));
        },
        delete: async (hash) => {
            if (!storage)
                return false;
            return storage.delete(toHex(hash));
        },
    };
}
function toRouterOptions(options) {
    const remoteRouteIds = options.sourceIds ?? ['p2p', 'blossom'];
    return {
        htl: options.htl,
        preferredRouteIds: options.skipPrimary ? undefined : ['idb'],
        allowedRouteIds: options.skipPrimary
            ? remoteRouteIds
            : options.sourceIds
                ? ['idb', ...remoteRouteIds]
                : undefined,
    };
}
function createBlobRouter(primary) {
    const blossomRoute = {
        id: 'blossom',
        isAvailable: () => !!blossom?.getReadServers().length,
        read: async (request, context) => blossom
            ? blobReplyFromNullable(await blossom.fetch(toHex(request.hash), context?.signal))
            : BLOB_NO_RESULT,
    };
    return new BlobRouter([
        new StoreBlobRoute('idb', primary),
        p2pPeerRoutes,
        blossomRoute,
    ], {
        requestTimeoutMs: BLOB_READ_TIMEOUT_MS,
        hedgeDelayMs: ROUTE_HEDGE_DELAY_MS,
        initialCooldownMs: ROUTE_INITIAL_COOLDOWN_MS,
        maxCooldownMs: ROUTE_MAX_COOLDOWN_MS,
        maxInFlight: 2,
    });
}
function createRoutedStore(primary) {
    return {
        put: (hash, data) => primary.put(hash, data),
        get: async (hash) => (await loadBlobData(toHex(hash)))?.data ?? null,
        has: (hash) => primary.has(hash),
        delete: (hash) => primary.delete(hash),
    };
}
async function getPlaintextFileSize(fileCid) {
    if (!tree)
        return null;
    if (!fileCid.key) {
        return tree.getSize(fileCid.hash);
    }
    return getEncryptedFileSize(tree, fileCid.hash, fileCid.key);
}
function decodeDownloadName(path) {
    try {
        return decodeURIComponent(path.split('/').pop() || 'file');
    }
    catch {
        return path.split('/').pop() || 'file';
    }
}
function postMediaError(port, requestId, message) {
    emitDiagnostic('warn', 'media', 'media-request-error', message, { requestId });
    const response = { type: 'error', requestId, message };
    port.postMessage(response);
}
async function handleMediaFileRequest(port, request) {
    if (!tree) {
        emitDiagnostic('error', 'media', 'worker-not-initialized', 'Worker not initialized for media request', {
            requestId: request.requestId,
        });
        postMediaError(port, request.requestId, 'Worker not initialized');
        return;
    }
    const requestTree = mediaTree ?? tree;
    const onReadRetry = (offset, attempt, delayMs, error) => {
        emitDiagnostic('debug', 'media', 'stream-retry', 'Retrying media stream after a transient read error', {
            requestId: request.requestId, offset, attempt, delayMs, error: getErrorMessage(error),
        });
    };
    let rootCid;
    try {
        rootCid = nhashDecode(request.nhash);
    }
    catch {
        emitDiagnostic('warn', 'media', 'invalid-nhash', 'Invalid nhash for media request', {
            requestId: request.requestId,
        });
        postMediaError(port, request.requestId, 'Invalid nhash');
        return;
    }
    emitDiagnostic('debug', 'media', 'request-start', 'Handling media request', {
        requestId: request.requestId,
        start: request.start,
        end: typeof request.end === 'number' ? request.end : null,
        rangeHeader: request.rangeHeader ?? null,
        head: request.head === true,
    });
    let cid = rootCid;
    const requestedPath = request.path.trim().replace(/^\/+/, '');
    if (requestedPath) {
        emitDiagnostic('debug', 'media', 'path-resolve-start', 'Resolving media path', {
            requestId: request.requestId,
            path: requestedPath,
        });
        const rootIsDirectory = await detectMediaDirectoryWithRetries(requestTree, rootCid, requestedPath, request.requestId);
        emitDiagnostic('debug', 'media', 'path-resolve-root-kind', 'Resolved root directory status for media request', {
            requestId: request.requestId,
            path: requestedPath,
            rootIsDirectory,
        });
        if (rootIsDirectory) {
            emitDiagnostic('debug', 'media', 'path-resolve-lookup', 'Looking up media path inside a directory root', {
                requestId: request.requestId,
                path: requestedPath,
            });
            const resolved = await resolveMediaPathWithRetries(requestTree, rootCid, requestedPath, request.requestId);
            if (resolved) {
                cid = resolved.cid;
                emitDiagnostic('debug', 'media', 'path-resolved', 'Resolved media path to a CID', {
                    requestId: request.requestId,
                    path: requestedPath,
                    type: resolved.type,
                });
            }
            else {
                emitDiagnostic('warn', 'media', 'file-not-found', 'Media file path not found', {
                    requestId: request.requestId,
                });
                postMediaError(port, request.requestId, 'File not found');
                return;
            }
        }
        else {
            emitDiagnostic('debug', 'media', 'root-is-file', 'Using the root CID directly for a file media request', {
                requestId: request.requestId,
                path: requestedPath,
            });
        }
    }
    const sizeHint = typeof request.sizeHint === 'number' && Number.isFinite(request.sizeHint) && request.sizeHint > 0
        ? Math.floor(request.sizeHint)
        : undefined;
    const isStreamingStartupRequestWithoutKnownSize = !request.head
        && !sizeHint
        && !request.rangeHeader
        && (!Number.isFinite(request.start) || request.start <= 0)
        && typeof request.end !== 'number'
        && (!request.rangeHeader || shouldSendMediaHeadersBeforeFirstChunk(request.mimeType));
    if (isStreamingStartupRequestWithoutKnownSize) {
        const responseHeaders = {
            'content-type': request.mimeType || 'application/octet-stream',
            'accept-ranges': 'bytes',
        };
        if (request.download) {
            const fileName = decodeDownloadName(request.path).replace(/["\\]/g, '_');
            responseHeaders['content-disposition'] = `attachment; filename="${fileName}"`;
        }
        const headersMessage = {
            type: 'headers',
            requestId: request.requestId,
            status: 200,
            totalSize: 0,
            headers: responseHeaders,
        };
        const sendHeadersBeforeStartupChunk = request.download === true
            || shouldSendMediaHeadersBeforeFirstChunk(request.mimeType);
        if (sendHeadersBeforeStartupChunk) {
            port.postMessage(headersMessage);
            emitDiagnostic('debug', 'media', 'headers-sent', 'Sent media response headers', {
                requestId: request.requestId,
                totalSize: 0,
                status: 200,
                start: 0,
                end: null,
            });
        }
        const startupChunk = await readStartupMediaRangeWithRetries(requestTree, cid, 0, STARTUP_OPEN_ENDED_RANGE_WINDOW_BYTES);
        let startupBytesSent = 0;
        if (!sendHeadersBeforeStartupChunk) {
            port.postMessage(headersMessage);
            emitDiagnostic('debug', 'media', 'headers-sent', 'Sent media response headers', {
                requestId: request.requestId,
                totalSize: 0,
                status: 200,
                start: 0,
                end: null,
            });
        }
        for (let offset = 0; offset < startupChunk.byteLength; offset += MEDIA_CHUNK_SIZE) {
            const chunk = startupChunk.slice(offset, offset + MEDIA_CHUNK_SIZE);
            if (chunk.byteLength === 0) {
                continue;
            }
            startupBytesSent += chunk.byteLength;
            if (offset === 0) {
                emitDiagnostic('debug', 'media', 'first-chunk', 'Emitting first unbounded media chunk', {
                    requestId: request.requestId,
                    bytes: chunk.byteLength,
                });
            }
            const transferableChunk = cloneTransferableBytes(chunk);
            const chunkMessage = {
                type: 'chunk',
                requestId: request.requestId,
                data: transferableChunk,
            };
            port.postMessage(chunkMessage, [transferableChunk.buffer]);
        }
        const stream = readFileStreamWithRetries(requestTree, cid, startupBytesSent, MEDIA_STREAM_PREFETCH, onReadRetry);
        for await (const chunk of stream) {
            const transferableChunk = cloneTransferableBytes(chunk);
            const chunkMessage = {
                type: 'chunk',
                requestId: request.requestId,
                data: transferableChunk,
            };
            port.postMessage(chunkMessage, [transferableChunk.buffer]);
        }
        emitDiagnostic('debug', 'media', 'request-complete', 'Completed media request without a precomputed size', {
            requestId: request.requestId,
            status: 200,
        });
        const doneMessage = { type: 'done', requestId: request.requestId };
        port.postMessage(doneMessage);
        return;
    }
    const totalSizeValue = sizeHint ?? await getPlaintextFileSize(cid);
    if (totalSizeValue === null) {
        emitDiagnostic('warn', 'media', 'size-not-found', 'Media file size unavailable', {
            requestId: request.requestId,
        });
        postMediaError(port, request.requestId, 'File not found');
        return;
    }
    const totalSize = totalSizeValue;
    if (totalSize === 0) {
        const headersMessage = {
            type: 'headers',
            requestId: request.requestId,
            status: 200,
            totalSize,
            headers: {
                'content-type': request.mimeType || 'application/octet-stream',
                'accept-ranges': 'bytes',
                'content-length': '0',
            },
        };
        port.postMessage(headersMessage);
        const doneMessage = { type: 'done', requestId: request.requestId };
        port.postMessage(doneMessage);
        return;
    }
    const parsedRange = parseHttpByteRange(request.rangeHeader, totalSize);
    if (parsedRange.kind === 'unsatisfiable') {
        const headers = {
            type: 'headers',
            requestId: request.requestId,
            status: 416,
            totalSize,
            headers: {
                'content-type': request.mimeType || 'application/octet-stream',
                'content-range': `bytes */${totalSize}`,
            },
        };
        port.postMessage(headers);
        const done = { type: 'done', requestId: request.requestId };
        port.postMessage(done);
        return;
    }
    const defaultStart = Number.isFinite(request.start) ? Math.max(0, Math.floor(request.start)) : 0;
    const start = parsedRange.kind === 'range' ? parsedRange.range.start : defaultStart;
    if (start >= totalSize) {
        const headers = {
            type: 'headers',
            requestId: request.requestId,
            status: 416,
            totalSize,
            headers: {
                'content-type': request.mimeType || 'application/octet-stream',
                'content-range': `bytes */${totalSize}`,
            },
        };
        port.postMessage(headers);
        const done = { type: 'done', requestId: request.requestId };
        port.postMessage(done);
        return;
    }
    const requestedEnd = parsedRange.kind === 'range'
        ? parsedRange.range.endInclusive
        : Number.isFinite(request.end) && typeof request.end === 'number'
            ? Math.floor(request.end)
            : totalSize - 1;
    const openEndedRangeWindowBytes = getOpenEndedRangeWindowBytes(start);
    const cappedRequestedEnd = parsedRange.kind === 'range' && isOpenEndedHttpByteRange(request.rangeHeader)
        ? Math.min(requestedEnd, start + openEndedRangeWindowBytes - 1)
        : requestedEnd;
    const end = Math.min(totalSize - 1, Math.max(start, cappedRequestedEnd));
    const isPartial = parsedRange.kind === 'range' || start !== 0 || end !== totalSize - 1;
    const expectedLength = end - start + 1;
    const responseHeaders = {
        'content-type': request.mimeType || 'application/octet-stream',
        'accept-ranges': 'bytes',
        'content-length': String(expectedLength),
    };
    if (isPartial) {
        responseHeaders['content-range'] = `bytes ${start}-${end}/${totalSize}`;
    }
    if (request.download) {
        const fileName = decodeDownloadName(request.path).replace(/["\\]/g, '_');
        responseHeaders['content-disposition'] = `attachment; filename="${fileName}"`;
    }
    const headersMessage = {
        type: 'headers',
        requestId: request.requestId,
        status: isPartial ? 206 : 200,
        totalSize,
        headers: responseHeaders,
    };
    const sendHeadersBeforeFirstChunk = !request.head
        && (request.download === true || shouldSendMediaHeadersBeforeFirstChunk(request.mimeType));
    const shouldBufferStartupRange = !request.head
        && parsedRange.kind === 'range'
        && isOpenEndedHttpByteRange(request.rangeHeader)
        && start === 0
        && expectedLength <= STARTUP_OPEN_ENDED_RANGE_WINDOW_BYTES;
    if (shouldBufferStartupRange) {
        if (sendHeadersBeforeFirstChunk) {
            port.postMessage(headersMessage);
            emitDiagnostic('debug', 'media', 'headers-sent', 'Sent media response headers', {
                requestId: request.requestId,
                totalSize,
                status: isPartial ? 206 : 200,
                start,
                end,
            });
        }
        const buffered = await readStartupMediaRangeWithRetries(requestTree, cid, start, end + 1);
        if (!sendHeadersBeforeFirstChunk) {
            port.postMessage(headersMessage);
            emitDiagnostic('debug', 'media', 'headers-sent', 'Sent media response headers', {
                requestId: request.requestId,
                totalSize,
                status: isPartial ? 206 : 200,
                start,
                end,
            });
        }
        for (let offset = 0; offset < buffered.byteLength; offset += MEDIA_CHUNK_SIZE) {
            const chunk = buffered.slice(offset, offset + MEDIA_CHUNK_SIZE);
            if (offset === 0) {
                emitDiagnostic('debug', 'media', 'first-chunk', 'Emitting first ranged media chunk', {
                    requestId: request.requestId,
                    bytes: chunk.byteLength,
                });
            }
            const transferableChunk = cloneTransferableBytes(chunk);
            const chunkMessage = {
                type: 'chunk',
                requestId: request.requestId,
                data: transferableChunk,
            };
            port.postMessage(chunkMessage, [transferableChunk.buffer]);
        }
        emitDiagnostic('debug', 'media', 'request-complete', 'Completed media request', {
            requestId: request.requestId,
            totalSize,
            status: isPartial ? 206 : 200,
        });
        const doneMessage = { type: 'done', requestId: request.requestId };
        port.postMessage(doneMessage);
        return;
    }
    if (!request.head) {
        const stream = streamFileRangeChunks(requestTree, cid, start, end, MEDIA_CHUNK_SIZE, MEDIA_STREAM_PREFETCH, onReadRetry);
        const iterator = stream[Symbol.asyncIterator]();
        let firstChunk = null;
        if (sendHeadersBeforeFirstChunk) {
            port.postMessage(headersMessage);
            emitDiagnostic('debug', 'media', 'headers-sent', 'Sent media response headers', {
                requestId: request.requestId,
                totalSize,
                status: isPartial ? 206 : 200,
                start,
                end,
            });
            firstChunk = await readNextNonEmptyMediaChunk(iterator);
        }
        else {
            firstChunk = await readNextNonEmptyMediaChunk(iterator);
            port.postMessage(headersMessage);
            emitDiagnostic('debug', 'media', 'headers-sent', 'Sent media response headers', {
                requestId: request.requestId,
                totalSize,
                status: isPartial ? 206 : 200,
                start,
                end,
            });
        }
        if (firstChunk) {
            emitDiagnostic('debug', 'media', 'first-chunk', 'Emitting first ranged media chunk', {
                requestId: request.requestId,
                bytes: firstChunk.byteLength,
            });
            const transferableChunk = cloneTransferableBytes(firstChunk);
            const chunkMessage = {
                type: 'chunk',
                requestId: request.requestId,
                data: transferableChunk,
            };
            port.postMessage(chunkMessage, [transferableChunk.buffer]);
        }
        while (true) {
            const chunk = await readNextNonEmptyMediaChunk(iterator);
            if (!chunk) {
                break;
            }
            const transferableChunk = cloneTransferableBytes(chunk);
            const chunkMessage = {
                type: 'chunk',
                requestId: request.requestId,
                data: transferableChunk,
            };
            port.postMessage(chunkMessage, [transferableChunk.buffer]);
        }
    }
    else {
        port.postMessage(headersMessage);
        emitDiagnostic('debug', 'media', 'headers-sent', 'Sent media response headers', {
            requestId: request.requestId,
            totalSize,
            status: isPartial ? 206 : 200,
            start,
            end,
        });
    }
    emitDiagnostic('debug', 'media', 'request-complete', 'Completed media request', {
        requestId: request.requestId,
        totalSize,
        status: isPartial ? 206 : 200,
    });
    const doneMessage = { type: 'done', requestId: request.requestId };
    port.postMessage(doneMessage);
}
function registerMediaPort(port) {
    emitDiagnostic('info', 'media', 'port-registered', 'Registered media MessagePort');
    port.onmessage = (event) => {
        const data = event.data;
        if (!data || data.type !== 'hashtree-file' || typeof data.requestId !== 'string') {
            return;
        }
        if (typeof data.nhash !== 'string' || typeof data.path !== 'string') {
            emitDiagnostic('warn', 'media', 'invalid-request', 'Received invalid media request payload', {
                requestId: data.requestId,
            });
            postMediaError(port, data.requestId, 'Invalid media request');
            return;
        }
        const request = {
            type: 'hashtree-file',
            requestId: data.requestId,
            nhash: data.nhash,
            path: data.path,
            start: typeof data.start === 'number' ? data.start : 0,
            end: typeof data.end === 'number' ? data.end : undefined,
            rangeHeader: typeof data.rangeHeader === 'string' ? data.rangeHeader : null,
            sizeHint: typeof data.sizeHint === 'number' && Number.isFinite(data.sizeHint) && data.sizeHint > 0
                ? Math.floor(data.sizeHint)
                : undefined,
            mimeType: typeof data.mimeType === 'string' ? data.mimeType : undefined,
            download: !!data.download,
            head: !!data.head,
        };
        void handleMediaFileRequest(port, request).catch((err) => {
            postMediaError(port, request.requestId, getErrorMessage(err));
        });
    };
}
async function init(config, hasP2PProvider = false, peerListSupported = true, aggregateRouting = !peerListSupported) {
    resetState();
    p2pPeerRoutes.setEnabled(hasP2PProvider, peerListSupported, aggregateRouting);
    const storeName = config.storeName || DEFAULT_STORE_NAME;
    const maxBytes = config.storageMaxBytes || DEFAULT_STORAGE_MAX_BYTES;
    probeIntervalMs = config.connectivityProbeIntervalMs || DEFAULT_CONNECTIVITY_PROBE_INTERVAL_MS;
    nostrRelays = config.relays ?? [];
    diagnosticsEnabled = config.diagnosticsEnabled === true;
    diagnosticsMirrorToConsole = config.diagnosticsMirrorToConsole === true;
    if (diagnosticsEnabled || diagnosticsMirrorToConsole) {
        installTypedArraySetDebugHook();
    }
    storage = new IdbBlobStorage(storeName, maxBytes, (hashHexes) => {
        for (const hashHex of hashHexes)
            peerShareableHashes.delete(hashHex);
    });
    markEncryptedHashes(await storage.loadPeerShareAuthorizations(), peerShareableHashes);
    const primaryStore = createStorageStore();
    initTreeRootCache(primaryStore);
    blossom = new BlossomTransport(config.blossomServers || DEFAULT_BLOSSOM_SERVERS, (stats) => {
        publishBlossomBandwidth(stats);
    });
    blobRouter = createBlobRouter(primaryStore);
    routedStore = createRoutedStore(primaryStore);
    tree = new HashTree({ store: routedStore });
    mediaTree = tree;
    publishBlossomBandwidth(blossom.getBandwidthStats());
    emitDiagnostic('info', 'worker', 'initialized', 'Hashtree worker initialized', {
        storeName,
        relayCount: nostrRelays.length,
        diagnosticsMirrorToConsole,
    });
    startConnectivityProbeLoop();
    void emitConnectivityUpdate();
}
function nextPutBlobStreamId() {
    putBlobStreamCounter += 1;
    return `pbs_${Date.now()}_${putBlobStreamCounter}`;
}
function normalizeHashHex(value) {
    const normalized = `${value ?? ''}`.trim().toLowerCase();
    if (!normalized) {
        return undefined;
    }
    if (!/^[0-9a-f]{64}$/.test(normalized)) {
        throw new Error('Invalid raw block hash');
    }
    return normalized;
}
async function storeRawBlock(block) {
    if (!storage) {
        throw new Error('Worker storage not initialized');
    }
    const hashHex = normalizeHashHex(block.hashHex);
    const data = block.data.slice();
    const storedHashHex = hashHex
        ? (await storage.putByHash(hashHex, data), hashHex)
        : await storage.put(data);
    return {
        hashHex: storedHashHex,
        nhash: nhashEncode({ hash: fromHex(storedHashHex) }),
        data,
        mimeType: block.mimeType,
    };
}
async function uploadRawBlocks(blocks) {
    if (!blossom || blocks.length === 0 || blossom.getWriteServers().length === 0) {
        return;
    }
    const failures = [];
    let nextIndex = 0;
    const workerCount = Math.min(RAW_BLOCK_UPLOAD_CONCURRENCY, blocks.length);
    const uploadStores = Array.from({ length: workerCount }, () => blossom.createUploadStore());
    await Promise.all(uploadStores.map(async (store) => {
        while (nextIndex < blocks.length) {
            const block = blocks[nextIndex];
            nextIndex += 1;
            if (!block) {
                continue;
            }
            try {
                await store.put(fromHex(block.hashHex), block.data, block.mimeType || 'application/octet-stream');
            }
            catch (error) {
                failures.push({
                    hashHex: block.hashHex,
                    error: error instanceof Error ? error : new Error(String(error)),
                });
            }
        }
    }));
    if (failures.length > 0) {
        const detail = failures
            .slice(0, 3)
            .map(({ hashHex, error }) => `${hashHex}: ${error.message}`)
            .join('; ');
        throw new Error(detail ? `Raw block upload failed: ${detail}` : 'Raw block upload failed');
    }
    await authorizePeerSharing(blocks.map(({ hashHex }) => hashHex));
}
async function storeAndMaybeUploadRawBlocks(blocks, upload, peerShare) {
    const storedBlocks = await Promise.all(blocks.map((block) => storeRawBlock(block)));
    if (peerShare) {
        await authorizePeerSharing(storedBlocks.map(({ hashHex }) => hashHex));
    }
    if (upload) {
        await uploadRawBlocks(storedBlocks);
    }
    return storedBlocks;
}
function startBlossomUploadProgress(hashHex, nhash, fileCid) {
    if (!blossom || !tree)
        return;
    const writeServers = blossom.getWriteServers();
    if (writeServers.length === 0)
        return;
    const chunkProgressEmitIntervalMs = 100;
    const progress = {
        hashHex,
        nhash,
        totalServers: writeServers.length,
        processedServers: 0,
        uploadedServers: 0,
        skippedServers: 0,
        failedServers: 0,
        totalChunks: 0,
        processedChunks: 0,
        progressRatio: 0,
        complete: false,
    };
    const serverStats = new Map();
    for (const server of writeServers) {
        serverStats.set(server.url, { url: server.url, uploaded: 0, skipped: 0, failed: 0 });
    }
    let lastChunkProgressEmit = 0;
    const syncServerStatuses = () => {
        progress.serverStatuses = Array.from(serverStats.values())
            .map((status) => ({ ...status }))
            .sort((a, b) => a.url.localeCompare(b.url));
    };
    const emitProgress = () => {
        syncServerStatuses();
        respond({ type: 'uploadProgress', progress: { ...progress } });
    };
    emitProgress();
    const onUploadProgress = (serverUrl, status) => {
        const stats = serverStats.get(serverUrl);
        if (!stats)
            return;
        stats[status]++;
    };
    void (async () => {
        const uploadStore = blossom.createUploadStore(onUploadProgress);
        const result = await tree.push(fileCid, uploadStore, {
            onProgress: (current, total) => {
                if (total <= 0 || progress.complete)
                    return;
                const fraction = current / total;
                progress.totalChunks = total;
                progress.processedChunks = current;
                progress.progressRatio = Math.max(0, Math.min(1, fraction));
                const processedEstimate = Math.min(progress.totalServers, Math.max(0, Math.floor(fraction * progress.totalServers)));
                const serverEstimateChanged = processedEstimate !== progress.processedServers;
                if (serverEstimateChanged) {
                    progress.processedServers = processedEstimate;
                }
                const now = Date.now();
                const shouldEmitChunkProgress = now - lastChunkProgressEmit >= chunkProgressEmitIntervalMs || current >= total;
                if (serverEstimateChanged || shouldEmitChunkProgress) {
                    lastChunkProgressEmit = now;
                    emitProgress();
                }
            },
        });
        let uploadedServers = 0;
        let skippedServers = 0;
        let failedServers = 0;
        for (const [, stats] of serverStats) {
            if (stats.failed > 0) {
                failedServers++;
            }
            else if (stats.uploaded > 0) {
                uploadedServers++;
            }
            else {
                skippedServers++;
            }
        }
        progress.uploadedServers = uploadedServers;
        progress.skippedServers = skippedServers;
        progress.failedServers = failedServers;
        progress.processedServers = progress.totalServers;
        if (typeof progress.totalChunks === 'number' && progress.totalChunks > 0) {
            progress.processedChunks = progress.totalChunks;
        }
        progress.progressRatio = 1;
        progress.complete = true;
        if (result.failed > 0 && result.errors.length > 0) {
            progress.error = result.errors[0].error.message;
        }
        emitProgress();
    })().catch((err) => {
        if (progress.complete)
            return;
        progress.failedServers = progress.totalServers;
        progress.processedServers = progress.totalServers;
        if (typeof progress.totalChunks === 'number' && progress.totalChunks > 0) {
            progress.processedChunks = progress.totalChunks;
        }
        progress.progressRatio = 1;
        progress.complete = true;
        progress.error = getErrorMessage(err);
        emitProgress();
    });
}
function respondBlobStored(id, fileCid, upload) {
    const hashHex = toHex(fileCid.hash);
    const nhash = nhashEncode(fileCid);
    if (upload) {
        startBlossomUploadProgress(hashHex, nhash, fileCid);
    }
    respond({
        type: 'blobStored',
        id,
        hashHex,
        nhash,
    });
}
async function handleRequest(req, nostrSubscribe) {
    switch (req.type) {
        case 'init': {
            const peerListSupported = req.p2pPeerListSupported !== false;
            const aggregateRouting = req.p2pAggregateRouting ?? !peerListSupported;
            await init(req.config, req.p2pProviderEnabled === true, peerListSupported, aggregateRouting);
            respond({ type: 'ready', id: req.id });
            return;
        }
        case 'setP2PProviderState': {
            const peerListSupported = req.peerListSupported !== false;
            const aggregateRouting = req.aggregateRouting ?? !peerListSupported;
            setP2PProviderEnabled(req.enabled, peerListSupported, aggregateRouting);
            respond({ type: 'void', id: req.id });
            return;
        }
        case 'close': {
            resetState();
            respond({ type: 'void', id: req.id });
            return;
        }
        case 'putFile':
        case 'putBlob': {
            if (!storage || !blossom || !tree) {
                respond({ type: 'error', id: req.id, error: 'Worker not initialized' });
                return;
            }
            let fileCid;
            if (req.type === 'putBlob' && req.upload === false) {
                const hash = await tree.putBlob(req.data);
                fileCid = { hash };
            }
            else {
                const fileResult = await tree.putFile(req.data);
                fileCid = fileResult.cid;
                assertEncryptedUploadCid(fileCid);
                await markEncryptedTreeHashesAsPeerShareable(fileCid);
            }
            respondBlobStored(req.id, fileCid, req.type === 'putFile' ? req.upload === true : req.upload !== false);
            return;
        }
        case 'putBlock': {
            if (!storage) {
                respond({ type: 'error', id: req.id, error: 'Worker not initialized' });
                return;
            }
            const [storedBlock] = await storeAndMaybeUploadRawBlocks([{
                    data: req.data,
                    hashHex: req.hashHex,
                    mimeType: req.mimeType,
                }], req.upload === true, req.peerShare === true);
            respond({
                type: 'blockStored',
                id: req.id,
                block: {
                    hashHex: storedBlock.hashHex,
                    nhash: storedBlock.nhash,
                },
            });
            return;
        }
        case 'putBlocks': {
            if (!storage) {
                respond({ type: 'error', id: req.id, error: 'Worker not initialized' });
                return;
            }
            const storedBlocks = await storeAndMaybeUploadRawBlocks(req.blocks, req.upload === true, req.peerShare === true);
            respond({
                type: 'blocksStored',
                id: req.id,
                blocks: storedBlocks.map(({ hashHex, nhash }) => ({ hashHex, nhash })),
            });
            return;
        }
        case 'beginPutBlobStream': {
            if (!tree) {
                respond({ type: 'error', id: req.id, error: 'Worker not initialized' });
                return;
            }
            const upload = req.upload !== false;
            const streamId = nextPutBlobStreamId();
            const writer = tree.createStream({ unencrypted: !upload });
            activePutBlobStreams.set(streamId, { upload, writer });
            respond({ type: 'blobStreamStarted', id: req.id, streamId });
            return;
        }
        case 'appendPutBlobStream': {
            const stream = activePutBlobStreams.get(req.streamId);
            if (!stream) {
                respond({ type: 'void', id: req.id, error: 'Upload stream not found' });
                return;
            }
            await stream.writer.append(req.chunk);
            respond({ type: 'void', id: req.id });
            return;
        }
        case 'finishPutBlobStream': {
            const stream = activePutBlobStreams.get(req.streamId);
            if (!stream) {
                respond({ type: 'error', id: req.id, error: 'Upload stream not found' });
                return;
            }
            activePutBlobStreams.delete(req.streamId);
            const finalized = await stream.writer.finalize();
            const fileCid = finalized.key
                ? { hash: finalized.hash, key: finalized.key }
                : { hash: finalized.hash };
            if (stream.upload) {
                assertEncryptedUploadCid(fileCid);
                await markEncryptedTreeHashesAsPeerShareable(fileCid);
            }
            respondBlobStored(req.id, fileCid, stream.upload);
            return;
        }
        case 'cancelPutBlobStream': {
            activePutBlobStreams.delete(req.streamId);
            respond({ type: 'void', id: req.id });
            return;
        }
        case 'p2pFetchResult': {
            p2pBridge.resolveFetch(req.requestId, req.data, req.error);
            return;
        }
        case 'p2pPeerListResult': {
            p2pBridge.resolvePeerList(req.requestId, req.peerIds, req.error);
            return;
        }
        case 'getBlob': {
            if (!storage) {
                respond({ type: 'blob', id: req.id, error: 'Worker not initialized' });
                return;
            }
            let loaded;
            try {
                loaded = req.forPeer
                    ? await loadPeerBlobData(req.hashHex, req.sourceIds)
                    : await loadBlobData(req.hashHex, {
                        sourceIds: req.sourceIds,
                        skipPrimary: req.skipPrimary,
                        htl: req.htl,
                    });
            }
            catch (error) {
                respond({ type: 'blob', id: req.id, error: getErrorMessage(error) });
                return;
            }
            if (!loaded) {
                respond({
                    type: 'blob',
                    id: req.id,
                    ...(req.forPeer ? {} : { error: 'Blob not found' }),
                });
                return;
            }
            const transferable = cloneTransferableBytes(loaded.data);
            respond({ type: 'blob', id: req.id, data: transferable, source: loaded.source }, [transferable.buffer]);
            return;
        }
        case 'hasBlob': {
            if (!storage) {
                respond({ type: 'availability', id: req.id, available: false, error: 'Worker not initialized' });
                return;
            }
            const result = await hasBlobData(req.hashHex, {
                sourceIds: req.sourceIds,
                skipPrimary: req.skipPrimary,
            });
            respond({
                type: 'availability',
                id: req.id,
                available: result.available,
                size: result.size,
                source: result.source,
            });
            return;
        }
        case 'registerMediaPort': {
            if (!storage) {
                respond({ type: 'void', id: req.id, error: 'Worker not initialized' });
                return;
            }
            registerMediaPort(req.port);
            respond({ type: 'void', id: req.id });
            return;
        }
        case 'setBlossomServers': {
            if (!blossom) {
                respond({ type: 'void', id: req.id, error: 'Worker not initialized' });
                return;
            }
            blossom.setServers(req.servers);
            startConnectivityProbeLoop();
            respond({ type: 'void', id: req.id });
            void emitConnectivityUpdate();
            return;
        }
        case 'setStorageMaxBytes': {
            if (!storage) {
                respond({ type: 'void', id: req.id, error: 'Worker not initialized' });
                return;
            }
            storage.setMaxBytes(req.maxBytes);
            respond({ type: 'void', id: req.id });
            return;
        }
        case 'getStorageStats': {
            if (!storage) {
                respond({
                    type: 'storageStats',
                    id: req.id,
                    items: 0,
                    bytes: 0,
                    maxBytes: 0,
                    error: 'Worker not initialized',
                });
                return;
            }
            const stats = await storage.getStats();
            respond({ type: 'storageStats', id: req.id, ...stats });
            return;
        }
        case 'probeConnectivity': {
            if (!blossom) {
                respond({ type: 'connectivity', id: req.id, error: 'Worker not initialized' });
                return;
            }
            const state = await probeConnectivity(blossom.getServers());
            respond({ type: 'connectivity', id: req.id, state });
            return;
        }
        case 'resolveRoot': {
            if (!tree) {
                respond({ type: 'cid', id: req.id, error: 'Worker not initialized' });
                return;
            }
            try {
                const cid = await resolveRootPathFromRelays(tree, nostrRelays, req.npub, req.path, req.timeoutMs, req.settleMs, nostrSubscribe);
                respond({ type: 'cid', id: req.id, cid: cid ?? undefined });
            }
            catch (err) {
                respond({ type: 'cid', id: req.id, error: getErrorMessage(err) });
            }
            return;
        }
        case 'watchRoot': {
            if (!tree) {
                respond({ type: 'rootWatchStarted', id: req.id, watchId: '', error: 'Worker not initialized' });
                return;
            }
            const watchId = nextRootWatchId();
            try {
                const watch = await watchRootPathFromRelays(tree, nostrRelays, req.npub, req.path, (cid) => {
                    respond({ type: 'rootUpdate', watchId, cid: cid ?? undefined });
                }, req.timeoutMs, req.settleMs, nostrSubscribe);
                activeRootWatches.set(watchId, { close: watch.close });
                respond({
                    type: 'rootWatchStarted',
                    id: req.id,
                    watchId,
                    ...(watch.initialCid ? { cid: watch.initialCid } : {}),
                });
            }
            catch (err) {
                respond({ type: 'rootWatchStarted', id: req.id, watchId: '', error: getErrorMessage(err) });
            }
            return;
        }
        case 'unwatchRoot': {
            const watch = activeRootWatches.get(req.watchId);
            activeRootWatches.delete(req.watchId);
            if (watch) {
                await Promise.resolve(watch.close()).catch(() => undefined);
            }
            respond({ type: 'void', id: req.id });
            return;
        }
    }
}
function isWorkerRequestMessage(value) {
    return Boolean(value
        && typeof value === 'object'
        && typeof value.type === 'string');
}
export function attachHashtreeWorker(target = self, options = {}) {
    if (endpoint && endpointListener) {
        endpoint.removeEventListener('message', endpointListener);
    }
    endpoint = target;
    endpointListener = ((event) => {
        const req = event.data;
        const runtime = {
            get tree() {
                return tree;
            },
            get store() {
                return routedStore;
            },
            postMessage(message, transfer = []) {
                target.postMessage(message, transfer);
            },
        };
        if (options.handleExtensionRequest?.(req, runtime)) {
            return;
        }
        if (!isWorkerRequestMessage(req)) {
            return;
        }
        void handleRequest(req, options.nostrSubscribe).catch((err) => {
            respond({ type: 'error', id: req.id, error: getErrorMessage(err) });
        });
    });
    endpoint.addEventListener('message', endpointListener);
    endpoint.start?.();
    return () => {
        target.removeEventListener('message', endpointListener);
        if (endpoint === target) {
            endpoint = null;
            endpointListener = null;
        }
    };
}
//# sourceMappingURL=worker.js.map