/**
 * Hashtree Worker
 *
 * Dedicated worker that owns:
 * - HashTree + DexieStore (IndexedDB storage)
 * - FIPS-backed mesh provider requests (P2P data transfer)
 *
 * Main thread communicates via postMessage.
 * NIP-07 signing/encryption delegated back to main thread.
 */
import { BLOB_NO_RESULT, HashTree, BlossomStore, blobReplyFromNullable, toHex } from '@hashtree/core';
import { BlobRouter } from '@hashtree/mesh';
import { DexieStore } from '@hashtree/dexie';
import { initTreeRootCache, getCachedRootInfo, setCachedRoot, mergeCachedRootKey, clearMemoryCache } from './treeRootCache';
import { handleTreeRootEvent, isTreeRootEvent, setNotifyCallback as setTreeRootNotifyCallback, subscribeToTreeRoots, unsubscribeFromTreeRoots } from './treeRootSubscription';
import { AuthorBlossomServerTracker } from './authorBlossomServers';
import { BLOSSOM_SERVER_LIST_KIND } from '@hashtree/nostr';
import { initNostrRuntime, addSource, removeSource, query as queryNostr, ingestEvents, closeNostrRuntime, subscribe as nostrSubscribe, unsubscribe as nostrUnsubscribe, publish as nostrPublish, setOnEvent, setOnEose, getRelayStats as getNostrRelayStats, republishTrees, republishTree, setRelays as nostrSetRelays, } from './nostrRuntime';
import { initIdentity, setIdentity, clearIdentity } from './identity';
import { setResponseSender, signEvent, clearConversationKeyCache, handleSignedResponse, handleEncryptedResponse, handleDecryptedResponse, } from './signing';
import { SocialGraph } from 'nostr-social-graph';
import { loadGraphBootstrap, startGraphSync } from 'nostr-social-graph/publicGraphSync';
import { loadBundledGraphBootstrap } from './graphBootstrap.js';
import { cloneTransferableBytes } from '../transferableBytes';
import { InFlightReads, copyBlobBytes } from '../inFlightReads';
import Dexie from 'dexie';
import { getErrorMessage } from './utils/errorMessage';
import { DEFAULT_BOOTSTRAP_PUBKEY } from './utils/constants';
import * as nip19 from 'nostr-tools/nip19';
// Dexie database for social graph persistence
class SocialGraphDB extends Dexie {
    socialGraph;
    constructor() {
        super('hashtree-social-graph');
        this.version(1).stores({
            socialGraph: '&id',
        });
    }
}
const socialGraphDB = new SocialGraphDB();
import { initMediaHandler, registerMediaPort } from './mediaHandler';
import { resolveRootPath } from './rootPathResolver';
import { BlossomBandwidthTracker } from '../capabilities/blossomBandwidthTracker';
import { connectNostrSource } from '../nostrSourcePort';
import { evictWorkerCache } from './eventIndex';
const nostrQueries = new Map();
const nostrSourceBridges = new Map();
import { P2PBridge } from '../p2pBridge';
import { P2PPeerRoutes } from '../p2pPeerRoutes';
// Worker state
let tree = null;
let store = null;
let blobRouter = null;
const sharedBlobReads = new WeakMap();
let blossomStore = null;
let lastBlossomReadErrorNotifyAt = 0;
const BLOSSOM_READ_ERROR_NOTIFY_INTERVAL_MS = 2_000;
const blossomBandwidthTracker = new BlossomBandwidthTracker((stats) => {
    respond({ type: 'blossomBandwidth', stats });
});
let _config = null;
const P2P_PEER_LIST_TIMEOUT_MS = 5000;
const REMOTE_READ_TIMEOUT_MS = 15000;
const p2pBridge = new P2PBridge({
    respond,
    fetchTimeoutMs: REMOTE_READ_TIMEOUT_MS,
    peerListTimeoutMs: P2P_PEER_LIST_TIMEOUT_MS,
});
const p2pPeerRoutes = new P2PPeerRoutes(p2pBridge);
const treeRootSubscriptionRefs = new Map();
const authorBlossomTracker = new AuthorBlossomServerTracker();
const OWN_BLOSSOM_SUB_ID = 'own-blossom-servers';
let ownBlossomSubscribedPubkey = null;
let lastEmittedOwnBlossomServersHash = '';
const blossomUploadListeners = new Set();
function emitOwnBlossomServers(force = false) {
    const servers = authorBlossomTracker.getCachedOwnServers();
    const hash = JSON.stringify(servers);
    if (!force && hash === lastEmittedOwnBlossomServersHash)
        return;
    lastEmittedOwnBlossomServersHash = hash;
    respond({ type: 'ownBlossomServers', servers });
}
function syncOwnBlossomSubscription(pubkey) {
    const normalized = pubkey ? pubkey.trim().toLowerCase() || null : null;
    const shouldSubscribe = authorBlossomTracker.isOwnDiscoveryEnabled() && normalized !== null;
    if (!shouldSubscribe) {
        if (ownBlossomSubscribedPubkey !== null) {
            nostrUnsubscribe(OWN_BLOSSOM_SUB_ID);
            ownBlossomSubscribedPubkey = null;
        }
        return;
    }
    if (ownBlossomSubscribedPubkey === normalized)
        return;
    if (ownBlossomSubscribedPubkey !== null) {
        nostrUnsubscribe(OWN_BLOSSOM_SUB_ID);
    }
    ownBlossomSubscribedPubkey = normalized;
    nostrSubscribe(OWN_BLOSSOM_SUB_ID, [{ kinds: [BLOSSOM_SERVER_LIST_KIND], authors: [normalized], limit: 1 }]);
}
function makeAuthorTrustPredicate(maxFollowDistance) {
    if (maxFollowDistance === undefined || !Number.isFinite(maxFollowDistance) || maxFollowDistance < 0) {
        return undefined;
    }
    return (pubkeyHex) => {
        if (!socialGraph)
            return false;
        const distance = socialGraph.getFollowDistance(pubkeyHex);
        return Number.isFinite(distance) && distance <= maxFollowDistance;
    };
}
function beginPerPushServerTracking(serverUrls) {
    const statusByServer = new Map();
    for (const url of serverUrls) {
        statusByServer.set(url, { url, uploaded: 0, failed: 0, skipped: 0 });
    }
    const listener = (serverUrl, status) => {
        let entry = statusByServer.get(serverUrl);
        if (!entry) {
            entry = { url: serverUrl, uploaded: 0, failed: 0, skipped: 0 };
            statusByServer.set(serverUrl, entry);
        }
        entry[status]++;
    };
    blossomUploadListeners.add(listener);
    return {
        finish: () => {
            blossomUploadListeners.delete(listener);
            return Array.from(statusByServer.values());
        },
    };
}
function applyEffectiveBlossomServers(servers, reason) {
    if (servers.length > 0) {
        blossomStore = createTrackedBlossomStore(servers);
        console.log(`[Worker] BlossomStore ${reason} with`, servers.length, 'servers');
    }
    else {
        blossomStore = null;
        console.log('[Worker] BlossomStore disabled (no servers configured)');
    }
    emitBlossomBandwidthSnapshot();
}
// Storage quota management
let storageMaxBytes = 1024 * 1024 * 1024; // Default 1GB
let evictionCheckPending = false;
let evictionCheckRequested = false;
const EVICTION_CHECK_DEBOUNCE_MS = 5000; // Debounce eviction checks
/**
 * Run storage eviction if over limit.
 * Debounced to avoid running too frequently after many puts.
 */
function runEvictionCheck() {
    if (!store)
        return;
    evictionCheckRequested = true;
    if (evictionCheckPending)
        return;
    evictionCheckPending = true;
    setTimeout(async () => {
        evictionCheckRequested = false;
        try {
            if (!store)
                return;
            const evicted = await evictWorkerCache(store, _config?.storeName || 'hashtree-worker', storageMaxBytes);
            if (evicted > 0) {
                console.log(`[Worker] Eviction completed, removed ${evicted} entries`);
            }
        }
        catch (err) {
            console.error('[Worker] Eviction error:', err);
        }
        finally {
            evictionCheckPending = false;
            if (evictionCheckRequested)
                runEvictionCheck();
        }
    }, EVICTION_CHECK_DEBOUNCE_MS);
}
let blossomProgress = null;
const BLOSSOM_PROGRESS_THROTTLE_MS = 100; // Throttle progress updates to every 100ms
function initBlossomProgress(sessionId, totalChunks, serverUrls) {
    const serverStatus = new Map();
    for (const url of serverUrls) {
        serverStatus.set(url, { url, uploaded: 0, failed: 0, skipped: 0 });
    }
    blossomProgress = {
        sessionId,
        totalChunks,
        processedChunks: 0,
        serverStatus,
        lastNotifyTime: 0,
    };
}
function updateBlossomProgress(serverUrl, status) {
    for (const listener of blossomUploadListeners) {
        listener(serverUrl, status);
    }
    if (!blossomProgress)
        return;
    const serverStat = blossomProgress.serverStatus.get(serverUrl);
    if (serverStat) {
        serverStat[status]++;
    }
    // Count as processed when all servers have responded for this chunk
    // We track per-server, so check if any server completed this chunk
    const allServersDone = Array.from(blossomProgress.serverStatus.values()).every(s => (s.uploaded + s.skipped + s.failed) > (blossomProgress.processedChunks));
    if (allServersDone) {
        blossomProgress.processedChunks++;
    }
    // Throttle progress updates
    const now = Date.now();
    if (now - blossomProgress.lastNotifyTime >= BLOSSOM_PROGRESS_THROTTLE_MS ||
        blossomProgress.processedChunks >= blossomProgress.totalChunks) {
        blossomProgress.lastNotifyTime = now;
        notifyBlossomProgress();
    }
}
function notifyBlossomProgress() {
    if (!blossomProgress)
        return;
    const progress = {
        sessionId: blossomProgress.sessionId,
        totalChunks: blossomProgress.totalChunks,
        processedChunks: blossomProgress.processedChunks,
        servers: Array.from(blossomProgress.serverStatus.values()),
    };
    respond({ type: 'blossomUploadProgress', progress });
}
function clearBlossomProgress() {
    blossomProgress = null;
}
/**
 * Push a tree to blossom servers explicitly
 * Uses tree.push() to walk the tree and upload all chunks
 */
async function handlePushToBlossom(id, cidHash, cidKey, treeName) {
    if (!tree || !blossomStore) {
        respond({ type: 'blossomPushResult', id, pushed: 0, skipped: 0, failed: 0, error: 'Tree or BlossomStore not initialized' });
        return;
    }
    const cid = cidKey ? { hash: cidHash, key: cidKey } : { hash: cidHash };
    const name = treeName || 'unknown';
    let lastNotify = 0;
    const pushTracker = beginPerPushServerTracking(blossomStore.getWriteServers());
    try {
        console.log('[Worker] Starting blossom push for:', name);
        const result = await tree.push(cid, blossomStore, {
            onProgress: (current, total) => {
                // Update old blossom progress if session is active
                if (blossomProgress) {
                    blossomProgress.processedChunks = current;
                    blossomProgress.totalChunks = total;
                    notifyBlossomProgress();
                }
                // Also emit new-style progress events (throttled)
                const now = Date.now();
                if (now - lastNotify >= 100 || current === total) {
                    lastNotify = now;
                    respond({ type: 'blossomPushProgress', treeName: name, current, total });
                }
            },
        });
        const servers = pushTracker.finish();
        console.log('[Worker] Blossom push complete:', name, result, servers);
        // Extract error messages from failed uploads
        const errorMessages = result.errors.map(e => e.error.message);
        // Emit completion event
        respond({
            type: 'blossomPushComplete',
            treeName: name,
            pushed: result.pushed,
            skipped: result.skipped,
            failed: result.failed,
            servers,
        });
        respond({
            type: 'blossomPushResult',
            id,
            pushed: result.pushed,
            skipped: result.skipped,
            failed: result.failed,
            servers,
            errors: errorMessages.length > 0 ? errorMessages : undefined,
        });
    }
    catch (err) {
        pushTracker.finish();
        const error = getErrorMessage(err);
        console.error('[Worker] Blossom push failed:', error);
        respond({ type: 'blossomPushResult', id, pushed: 0, skipped: 0, failed: 0, error });
    }
}
/**
 * Count unique bytes in first 256 bytes (entropy check)
 */
function countUniqueBytes(data) {
    const sampleSize = Math.min(data.length, 256);
    const seen = new Set();
    for (let i = 0; i < sampleSize; i++) {
        seen.add(data[i]);
    }
    return seen.size;
}
const ENTROPY_THRESHOLD = 111; // From Blossom error "Unique: 97 (min: 111)"
/**
 * Push to Blossom with progress reporting
 */
async function pushToBlossomWithProgress(treeName, hash, key) {
    if (!tree || !blossomStore) {
        return { pushed: 0, skipped: 0, failed: 0, errors: [] };
    }
    const cid = key ? { hash, key } : { hash };
    let lastNotify = 0;
    // Pre-check: walk blocks and check entropy before uploading
    let lowEntropyCount = 0;
    for await (const block of tree.walkBlocks(cid)) {
        if (block.data.length >= 256) {
            const uniqueBytes = countUniqueBytes(block.data);
            if (uniqueBytes < ENTROPY_THRESHOLD) {
                lowEntropyCount++;
                console.warn(`[Worker] Low entropy blob detected: ${uniqueBytes} unique bytes (min: ${ENTROPY_THRESHOLD}), size: ${block.data.length}`);
            }
        }
    }
    if (lowEntropyCount > 0) {
        console.error(`[Worker] Found ${lowEntropyCount} low-entropy blobs in ${treeName} - data may not be encrypted!`);
        return {
            pushed: 0,
            skipped: 0,
            failed: lowEntropyCount,
            errors: [`Data not encrypted. Found ${lowEntropyCount} blobs with low entropy (< ${ENTROPY_THRESHOLD} unique bytes). Re-encryption required.`],
        };
    }
    const pushTracker = beginPerPushServerTracking(blossomStore.getWriteServers());
    let result;
    try {
        result = await tree.push(cid, blossomStore, {
            onProgress: (current, total) => {
                const now = Date.now();
                // Throttle to every 100ms
                if (now - lastNotify >= 100 || current === total) {
                    lastNotify = now;
                    respond({ type: 'blossomPushProgress', treeName, current, total });
                }
            },
        });
    }
    catch (err) {
        pushTracker.finish();
        throw err;
    }
    const servers = pushTracker.finish();
    const errorMessages = result.errors.map(e => e.error.message);
    respond({
        type: 'blossomPushComplete',
        treeName,
        pushed: result.pushed,
        skipped: result.skipped,
        failed: result.failed,
        servers,
    });
    return { pushed: result.pushed, skipped: result.skipped, failed: result.failed, errors: errorMessages };
}
/**
 * Republish all cached tree events to relays and push blobs to Blossom
 * @param prefix - Optional URL-encoded prefix to filter trees by d-tag
 */
async function handleRepublishTrees(id, prefix) {
    if (!_config?.pubkey) {
        respond({ type: 'republishResult', id, count: 0, error: 'Not logged in' });
        return;
    }
    // Track trees with encryption errors
    const encryptionErrors = [];
    // Create a push function that uses tree.push() with progress reporting
    const pushToBlossom = async (hash, key, treeName) => {
        // If no key, tree is unencrypted - add to encryption errors list
        if (!key) {
            console.log(`[Worker] Tree ${treeName} has no key - needs encryption`);
            encryptionErrors.push(treeName || 'unknown');
            return { pushed: 0, skipped: 0, failed: 1 };
        }
        const result = await pushToBlossomWithProgress(treeName || 'unknown', hash, key);
        // Check for encryption errors
        if (result.failed > 0 && result.errors.some(e => e.includes('not encrypted') || e.includes('Unique:'))) {
            encryptionErrors.push(treeName || 'unknown');
        }
        return result;
    };
    try {
        const count = await republishTrees(_config.pubkey, signEvent, pushToBlossom, prefix);
        respond({
            type: 'republishResult',
            id,
            count,
            encryptionErrors: encryptionErrors.length > 0 ? encryptionErrors : undefined,
        });
    }
    catch (err) {
        const error = getErrorMessage(err);
        console.error('[Worker] Republish failed:', error);
        respond({ type: 'republishResult', id, count: 0, error });
    }
}
async function handleRepublishTree(id, pubkey, treeName) {
    try {
        const success = await republishTree(pubkey, treeName);
        respond({ type: 'bool', id, value: success });
    }
    catch (err) {
        const error = getErrorMessage(err);
        console.error('[Worker] Republish tree failed:', error);
        respond({ type: 'bool', id, value: false, error });
    }
}
// SocialGraph state
const KIND_CONTACTS = 3; // kind:3 = contact list
let socialGraph = new SocialGraph(DEFAULT_BOOTSTRAP_PUBKEY);
let socialGraphVersion = 0;
let socialGraphSaveTimeout = null;
let socialGraphDirty = false;
let stopGraphCatchup;
let graphCatchupGeneration = 0;
let graphBootstrapGeneration = 0;
let graphBootstrapAbort;
let graphBootstrapEligible = false;
const rootGraphSubscriptions = new Set();
function stopSocialGraphSubscriptions() {
    for (const id of rootGraphSubscriptions)
        nostrUnsubscribe(id);
    rootGraphSubscriptions.clear();
}
let graphLifecycleGeneration = 0;
let graphPersistenceBlocked = true;
let expectedGraphRow;
function sameGraphRow(row) {
    if (expectedGraphRow === undefined)
        return row === undefined;
    if (!row || !(row.data instanceof Uint8Array) || row.updatedAt !== expectedGraphRow.updatedAt || row.data.length !== expectedGraphRow.data.length)
        return false;
    return row.data.every((byte, index) => byte === expectedGraphRow.data[index]);
}
function cancelGraphBootstrap() {
    graphBootstrapGeneration++;
    graphBootstrapAbort?.abort();
    graphBootstrapAbort = undefined;
}
async function configureGraphBootstrap() {
    cancelGraphBootstrap();
    const cfg = _config;
    if (cfg?.graphBootstrap !== true || !cfg.relays.length || !graphBootstrapEligible)
        return;
    const generation = graphBootstrapGeneration, lifecycle = graphLifecycleGeneration;
    const abort = graphBootstrapAbort = new AbortController();
    // Eligibility is checked before starting. A seed or newly received local list
    // may then be saved while this already-authorized signed upgrade is in flight.
    const current = () => generation === graphBootstrapGeneration && lifecycle === graphLifecycleGeneration &&
        _config === cfg && cfg.graphBootstrap === true && cfg.relays.length > 0 && !abort.signal.aborted;
    const install = async (fresh, persist = true) => {
        if (!current())
            return false;
        const expectedGraph = socialGraph, version = socialGraphVersion;
        // Merge the latest local state, including lists received during the download.
        // Keep the active graph untouched if a local edit arrives during the merge.
        await fresh.setRoot(expectedGraph.getRoot());
        await fresh.merge(expectedGraph);
        if (!current() || socialGraph !== expectedGraph || socialGraphVersion !== version)
            return false;
        socialGraph = fresh;
        notifySocialGraphVersionUpdate(persist);
        return true;
    };
    const upgrade = async (restartCatchup = false) => {
        try {
            const fresh = await loadGraphBootstrap({ root: DEFAULT_BOOTSTRAP_PUBKEY, signal: abort.signal });
            if (await install(fresh) && restartCatchup)
                configureGraphCatchup();
        }
        catch { /* Keep the local graph when signed discovery is unavailable or invalid. */ }
        finally {
            if (graphBootstrapAbort === abort)
                graphBootstrapAbort = undefined;
        }
    };
    if (cfg.graphBootstrapFallback) {
        try {
            await install(await loadBundledGraphBootstrap(cfg.graphBootstrapFallback, abort.signal), false);
        }
        catch { /* A missing packaged asset must not prevent configured-relay catch-up. */ }
        if (current())
            void upgrade(true);
        else if (graphBootstrapAbort === abort)
            graphBootstrapAbort = undefined;
    }
    else {
        // Existing clients without a packaged fallback retain their initialization order.
        await upgrade();
    }
}
function configureGraphCatchup() {
    const generation = ++graphCatchupGeneration;
    stopGraphCatchup?.();
    stopGraphCatchup = undefined;
    if (!_config?.relays.length || _config.graphReconciliation === false)
        return;
    const relays = [..._config.relays];
    void Promise.resolve().then(() => {
        if (generation !== graphCatchupGeneration)
            return;
        stopGraphCatchup = startGraphSync({ getGraph: () => socialGraph, relays,
            maxAuthors: 500, maxBytes: 2 * 1024 * 1024,
            onChange: () => { notifySocialGraphVersionUpdate(); scheduleFollowDistanceRefresh(); },
            onError: error => console.warn('[Worker] Public graph catch-up unavailable', error),
        });
    }).catch(error => console.warn('[Worker] Public graph catch-up unavailable', error));
}
const FOLLOW_DISTANCE_SETTLE_MS = 1000;
let followDistanceTimer = null;
function cancelFollowDistanceRefresh() {
    if (followDistanceTimer)
        clearTimeout(followDistanceTimer);
    followDistanceTimer = null;
}
/**
 * A follow-list change moves only the followed account itself in the graph library;
 * everyone reached through that account keeps the old distance until a full pass.
 * Run it once incoming lists have settled: a pass interrupted by a change starts over.
 */
function scheduleFollowDistanceRefresh() {
    cancelFollowDistanceRefresh();
    const graph = socialGraph, lifecycle = graphLifecycleGeneration;
    followDistanceTimer = setTimeout(() => {
        followDistanceTimer = null;
        const current = () => graph === socialGraph && lifecycle === graphLifecycleGeneration;
        if (!current())
            return;
        graph.recalculateFollowDistances(1_000, 100_000, () => { })
            .then(() => { if (current())
            notifySocialGraphVersionUpdate(); })
            .catch(error => console.warn('[Worker] Follow distance refresh failed', error));
    }, FOLLOW_DISTANCE_SETTLE_MS);
}
function notifySocialGraphVersionUpdate(persist = true) {
    socialGraphVersion++;
    self.postMessage({ type: 'socialGraphVersion', version: socialGraphVersion });
    if (_config?.authorBlossomMaxFollowDistance !== undefined) {
        const update = authorBlossomTracker.refresh();
        if (update.changed) {
            applyEffectiveBlossomServers(update.effectiveServers, 'updated after social graph trust refresh');
        }
    }
    // A packaged-only first visit must remain eligible for signed discovery next
    // time. Real local changes and accepted signed snapshots still become durable.
    if (!persist)
        return;
    graphBootstrapEligible = false;
    socialGraphDirty = true;
    // Debounce save - save 5 seconds after last update
    if (socialGraphSaveTimeout) {
        clearTimeout(socialGraphSaveTimeout);
    }
    socialGraphSaveTimeout = setTimeout(() => {
        saveSocialGraph();
    }, 5000);
}
let socialGraphSavePromise = null;
/**
 * Save social graph to IndexedDB
 */
async function saveSocialGraph() {
    if (!socialGraphDirty || graphPersistenceBlocked)
        return;
    const run = (async () => {
        const lifecycle = graphLifecycleGeneration, graph = socialGraph, version = socialGraphVersion;
        const expected = expectedGraphRow;
        try {
            const data = await graph.toBinary();
            if (lifecycle !== graphLifecycleGeneration || graph !== socialGraph || version !== socialGraphVersion)
                return;
            const next = { id: 'main', data, updatedAt: Date.now() };
            const saved = await socialGraphDB.transaction('rw', socialGraphDB.socialGraph, async () => {
                const row = await socialGraphDB.socialGraph.get('main');
                if (lifecycle !== graphLifecycleGeneration || graphPersistenceBlocked || expected !== expectedGraphRow)
                    return false;
                if (!sameGraphRow(row)) {
                    graphPersistenceBlocked = true;
                    graphBootstrapEligible = false;
                    cancelGraphBootstrap();
                    console.warn('[Worker] Retained social graph changed; preserving the other writer');
                    return false;
                }
                await socialGraphDB.socialGraph.put(next);
                return true;
            });
            if (!saved || lifecycle !== graphLifecycleGeneration)
                return;
            expectedGraphRow = { data: data.slice(), updatedAt: next.updatedAt };
            socialGraphDirty = socialGraphVersion !== version;
            console.log('[Worker] Social graph saved to IndexedDB:', data.byteLength, 'bytes');
        }
        catch (err) {
            // Unknown storage state is not permission to replace a retained snapshot.
            graphPersistenceBlocked = true;
            console.error('[Worker] Failed to save social graph:', err);
        }
    })();
    socialGraphSavePromise = run;
    try {
        await run;
    }
    finally {
        if (socialGraphSavePromise === run)
            socialGraphSavePromise = null;
    }
}
let socialGraphLoading = false;
let socialGraphLoadPromise = null;
function loadSocialGraph(rootPubkey, lifecycle) {
    const run = (async () => {
        socialGraphLoading = true;
        graphPersistenceBlocked = true;
        const cfg = _config;
        const current = () => lifecycle === graphLifecycleGeneration && _config === cfg && cfg !== null;
        try {
            const row = await socialGraphDB.socialGraph.get('main');
            if (!current())
                return 'cancelled';
            if (row !== undefined) {
                const expectedGraph = socialGraph;
                const loaded = await SocialGraph.fromBinary(rootPubkey, row.data);
                if (!current() || socialGraph !== expectedGraph)
                    return 'cancelled';
                const version = socialGraphVersion;
                if (socialGraph.size().follows || socialGraph.size().mutes)
                    await loaded.merge(socialGraph);
                if (!current() || socialGraph !== expectedGraph || socialGraphVersion !== version)
                    return 'cancelled';
                expectedGraphRow = { data: row.data.slice(), updatedAt: row.updatedAt };
                graphPersistenceBlocked = false;
                socialGraph = loaded;
                console.log('[Worker] Loaded social graph from IndexedDB, age:', Math.round((Date.now() - row.updatedAt) / 1000), 'seconds, size:', socialGraph.size());
                return 'loaded';
            }
            expectedGraphRow = undefined;
            graphPersistenceBlocked = false;
            console.log('[Worker] No saved social graph found, starting fresh');
            return 'missing';
        }
        catch (err) {
            if (!current())
                return 'cancelled';
            graphPersistenceBlocked = true;
            console.error('[Worker] Failed to load social graph; preserving existing storage:', err);
            return 'failed';
        }
        finally {
            if (current())
                socialGraphLoading = false;
        }
    })();
    socialGraphLoadPromise = run;
    void run.finally(() => {
        if (socialGraphLoadPromise === run)
            socialGraphLoadPromise = null;
    });
    return run;
}
// Set up response sender for signing module
setResponseSender((msg) => self.postMessage(msg));
// ============================================================================
// Message Handler
// ============================================================================
self.onmessage = async (e) => {
    const msg = e.data;
    try {
        switch (msg.type) {
            case 'attachNostrSource': {
                nostrSourceBridges.get(msg.sourceId)?.close();
                removeSource(msg.sourceId);
                const bridge = connectNostrSource(msg.port, msg.sourceId, msg.publishAcceptance);
                nostrSourceBridges.set(msg.sourceId, bridge);
                addSource(bridge.source);
                respond({ type: 'void', id: msg.id });
                break;
            }
            case 'detachNostrSource':
                removeSource(msg.sourceId);
                nostrSourceBridges.get(msg.sourceId)?.close();
                nostrSourceBridges.delete(msg.sourceId);
                respond({ type: 'void', id: msg.id });
                break;
            case 'cancelNostrQuery':
                nostrQueries.get(msg.requestId)?.abort();
                break;
            case 'query': {
                const controller = new AbortController();
                nostrQueries.set(msg.id, controller);
                try {
                    respond({ type: 'nostrQuery', id: msg.id, result: await queryNostr(msg.filters, { ...msg.options, signal: controller.signal }) });
                }
                catch (error) {
                    respond({ type: 'nostrQuery', id: msg.id, error: getErrorMessage(error) });
                }
                finally {
                    nostrQueries.delete(msg.id);
                }
                break;
            }
            // Lifecycle
            case 'init': {
                const peerListSupported = msg.p2pPeerListSupported !== false;
                const aggregateRouting = msg.p2pAggregateRouting ?? !peerListSupported;
                await handleInit(msg.id, msg.config, msg.p2pProviderEnabled === true, peerListSupported, aggregateRouting);
                break;
            }
            case 'close':
                await handleClose(msg.id);
                break;
            case 'setP2PProviderState': {
                const peerListSupported = msg.peerListSupported !== false;
                const aggregateRouting = msg.aggregateRouting ?? !peerListSupported;
                p2pPeerRoutes.setEnabled(msg.enabled, peerListSupported, aggregateRouting);
                respond({ type: 'void', id: msg.id });
                break;
            }
            case 'setIdentity':
                await handleSetIdentity(msg.id, msg.pubkey, msg.nsec);
                break;
            // Heartbeat
            case 'ping':
                respond({ type: 'pong', id: msg.id });
                break;
            // Store operations
            case 'get':
                await handleGet(msg.id, msg.hash);
                break;
            case 'put':
                await handlePut(msg.id, msg.hash, msg.data);
                break;
            case 'has':
                await handleHas(msg.id, msg.hash);
                break;
            case 'delete':
                await handleDelete(msg.id, msg.hash);
                break;
            // Tree operations
            case 'readFile':
                await handleReadFile(msg.id, msg.cid);
                break;
            case 'readFileRange':
                await handleReadFileRange(msg.id, msg.cid, msg.start, msg.end);
                break;
            case 'readFileStream':
                await handleReadFileStream(msg.id, msg.cid);
                break;
            case 'writeFile':
                await handleWriteFile(msg.id, msg.parentCid, msg.path, msg.data);
                break;
            case 'deleteFile':
                await handleDeleteFile(msg.id, msg.parentCid, msg.path);
                break;
            case 'listDir':
                await handleListDir(msg.id, msg.cid);
                break;
            case 'resolveRoot':
                await handleResolveRoot(msg.id, msg.npub, msg.path);
                break;
            case 'setTreeRootCache':
                await handleSetTreeRootCache(msg);
                break;
            case 'getTreeRootInfo':
                await handleGetTreeRootInfo(msg.id, msg.npub, msg.treeName);
                break;
            case 'mergeTreeRootKey':
                await handleMergeTreeRootKey(msg.id, msg.npub, msg.treeName, msg.hash, msg.key);
                break;
            case 'subscribeTreeRoots':
                await handleSubscribeTreeRoots(msg.id, msg.pubkey);
                break;
            case 'unsubscribeTreeRoots':
                await handleUnsubscribeTreeRoots(msg.id, msg.pubkey);
                break;
            // Nostr (TODO: Phase 2)
            case 'subscribe':
                await handleSubscribe(msg.id, msg.filters);
                break;
            case 'unsubscribe':
                await handleUnsubscribe(msg.id, msg.subId);
                break;
            case 'publish':
                await handlePublish(msg.id, msg.event);
                break;
            case 'ingestEvents':
                await ingestEvents(msg.events);
                respond({ type: 'void', id: msg.id });
                break;
            // Media streaming
            case 'registerMediaPort':
                registerMediaPort(msg.port, msg.debug);
                break;
            // Stats
            case 'getPeerStats':
                await handleGetPeerStats(msg.id);
                break;
            case 'getRelayStats':
                await handleGetRelayStats(msg.id);
                break;
            case 'getStorageStats':
                await handleGetStorageStats(msg.id);
                break;
            // Blossom configuration
            case 'setBlossomServers': {
                if (_config) {
                    _config.blossomServers = msg.servers;
                    if (msg.discoverOwnServers !== undefined) {
                        _config.discoverOwnBlossomServers = msg.discoverOwnServers;
                    }
                }
                if (msg.discoverOwnServers !== undefined) {
                    authorBlossomTracker.setDiscoverOwnServers(msg.discoverOwnServers);
                    syncOwnBlossomSubscription(_config?.pubkey ?? null);
                }
                const { effectiveServers } = authorBlossomTracker.setConfiguredServers(msg.servers ?? []);
                applyEffectiveBlossomServers(effectiveServers, 'updated');
                emitOwnBlossomServers();
                respond({ type: 'void', id: msg.id });
                break;
            }
            // Storage quota configuration
            case 'setStorageMaxBytes':
                storageMaxBytes = msg.maxBytes;
                console.log('[Worker] Storage limit set to', Math.round(storageMaxBytes / 1024 / 1024), 'MB');
                // Run eviction check immediately when limit changes
                runEvictionCheck();
                respond({ type: 'void', id: msg.id });
                break;
            // Relay configuration
            case 'setRelays': {
                cancelGraphBootstrap();
                graphCatchupGeneration++;
                stopGraphCatchup?.();
                stopGraphCatchup = undefined;
                if (_config) {
                    _config.relays = msg.relays;
                    _config.graphBootstrap = msg.graphBootstrap === true;
                }
                const lifecycle = graphLifecycleGeneration, cfg = _config, generation = graphBootstrapGeneration;
                await nostrSetRelays(msg.relays);
                if (lifecycle === graphLifecycleGeneration && _config === cfg && generation === graphBootstrapGeneration) {
                    configureGraphCatchup();
                    void configureGraphBootstrap();
                }
                console.log('[Worker] Relay configuration updated:', msg.relays.length, 'relays');
                respond({ type: 'void', id: msg.id });
                break;
            }
            // Blossom upload
            case 'pushToBlossom':
                handlePushToBlossom(msg.id, msg.cidHash, msg.cidKey, msg.treeName);
                break;
            case 'startBlossomSession':
                {
                    const serverUrls = blossomStore?.getWriteServers() || [];
                    initBlossomProgress(msg.sessionId, msg.totalChunks, serverUrls);
                    console.log('[Worker] Blossom session started:', msg.sessionId, 'chunks:', msg.totalChunks, 'servers:', serverUrls.length);
                    respond({ type: 'void', id: msg.id });
                }
                break;
            case 'endBlossomSession':
                clearBlossomProgress();
                console.log('[Worker] Blossom session ended');
                respond({ type: 'void', id: msg.id });
                break;
            // Republish cached tree events
            case 'republishTrees':
                handleRepublishTrees(msg.id, msg.prefix);
                break;
            case 'republishTree':
                handleRepublishTree(msg.id, msg.pubkey, msg.treeName);
                break;
            // SocialGraph operations
            case 'initSocialGraph':
                await handleInitSocialGraph(msg.id, msg.rootPubkey);
                break;
            case 'setSocialGraphRoot':
                await handleSetSocialGraphRoot(msg.id, msg.pubkey);
                break;
            case 'handleSocialGraphEvents':
                handleSocialGraphEvents(msg.id, msg.events);
                break;
            case 'mergeSocialGraphSnapshot':
                await handleMergeSocialGraphSnapshot(msg.id, msg.accountPubkey, msg.bytes, msg.graphRoot, msg.expectedSha256);
                break;
            case 'getFollowDistance':
                handleGetFollowDistance(msg.id, msg.pubkey);
                break;
            case 'isFollowing':
                handleIsFollowing(msg.id, msg.follower, msg.followed);
                break;
            case 'getFollows':
                handleGetFollowsList(msg.id, msg.pubkey);
                break;
            case 'getFollowers':
                handleGetFollowers(msg.id, msg.pubkey);
                break;
            case 'getFollowedByFriends':
                handleGetFollowedByFriends(msg.id, msg.pubkey);
                break;
            case 'fetchUserFollows':
                handleFetchUserFollows(msg.id, msg.pubkey);
                break;
            case 'fetchUserFollowers':
                handleFetchUserFollowers(msg.id, msg.pubkey);
                break;
            case 'getSocialGraphSize':
                handleGetSocialGraphSize(msg.id);
                break;
            // NIP-07 responses from main thread
            case 'signed':
                handleSignedResponse(msg.id, msg.event, msg.error);
                break;
            case 'encrypted':
                handleEncryptedResponse(msg.id, msg.ciphertext, msg.error);
                break;
            case 'decrypted':
                handleDecryptedResponse(msg.id, msg.plaintext, msg.error);
                break;
            case 'p2pFetchResult':
                p2pBridge.resolveFetch(msg.requestId, msg.data, msg.error);
                break;
            case 'p2pPeerListResult':
                p2pBridge.resolvePeerList(msg.requestId, msg.peerIds, msg.error);
                break;
            default:
                console.warn('[Worker] Unknown message type:', msg.type);
        }
    }
    catch (err) {
        const error = getErrorMessage(err);
        console.error('[Worker] Error handling message:', error);
        respond({ type: 'error', id: msg.id, error });
    }
};
// ============================================================================
// Response Helper
// ============================================================================
function respond(msg) {
    self.postMessage(msg);
}
function respondWithTransfer(msg, transfer) {
    // Worker scope postMessage takes options object with transfer property
    self.postMessage(msg, { transfer });
}
// ============================================================================
// Lifecycle Handlers
// ============================================================================
async function handleInit(id, cfg, hasP2PProvider, peerListSupported = true, aggregateRouting = !peerListSupported) {
    const lifecycle = ++graphLifecycleGeneration;
    const current = () => lifecycle === graphLifecycleGeneration && _config === cfg;
    try {
        graphPersistenceBlocked = true;
        cancelGraphBootstrap();
        graphBootstrapEligible = false;
        _config = cfg;
        p2pPeerRoutes.setEnabled(hasP2PProvider, peerListSupported, aggregateRouting);
        blossomBandwidthTracker.reset();
        emitBlossomBandwidthSnapshot();
        // Initialize Dexie/IndexedDB store
        const storeName = cfg.storeName || 'hashtree-worker';
        store = new DexieStore(storeName);
        blobRouter = createBlobRouter(store);
        tree = new HashTree({ store: createRoutedStore(store, blobRouter) });
        // Initialize tree root cache
        initTreeRootCache(store);
        console.log('[Worker] Initialized with DexieStore:', storeName);
        // Initialize identity
        initIdentity(cfg.pubkey, cfg.nsec);
        console.log('[Worker] User pubkey:', cfg.pubkey.slice(0, 16) + '...');
        // Initialize Blossom store with signer for uploads and progress callback
        treeRootSubscriptionRefs.clear();
        const { effectiveServers } = authorBlossomTracker.configure({
            enabled: cfg.discoverAuthorBlossomServers !== false,
            discoverOwnServers: cfg.discoverOwnBlossomServers !== false,
            ownPubkey: cfg.pubkey,
            isAuthorTrusted: makeAuthorTrustPredicate(cfg.authorBlossomMaxFollowDistance),
            allowLoopbackHttp: cfg.allowLoopbackAuthorBlossomServers === true,
            configuredServers: cfg.blossomServers ?? [],
        });
        if (effectiveServers.length > 0) {
            blossomStore = createTrackedBlossomStore(effectiveServers);
            console.log('[Worker] Initialized BlossomStore with', effectiveServers.length, 'servers');
        }
        else {
            blossomStore = null;
        }
        // Use the shared event runtime and the existing Hashtree block cache.
        await initNostrRuntime(cfg.relays, {
            store,
            storeName,
            reconciliation: cfg.reconciliation,
            indexedEventCache: cfg.indexedEventCache,
            onStorePersisted: runEvictionCheck,
        });
        if (!current())
            return;
        runEvictionCheck();
        console.log('[Worker] Nostr runtime initialized with', cfg.relays.length, 'relays');
        // Set up unified event handler for all subscriptions
        setOnEvent((subId, event, info) => {
            // Forward to main thread first: delivery never waits on root persistence.
            respond({ type: 'event', subId, event, info });
            if (isTreeRootEvent(event)) {
                handleTreeRootEvent(event).catch((err) => {
                    console.warn('[Worker] Failed to handle tree root event:', err);
                });
            }
            if (event.kind === BLOSSOM_SERVER_LIST_KIND) {
                const update = authorBlossomTracker.handleEvent(event);
                if (update.changed) {
                    applyEffectiveBlossomServers(update.effectiveServers, 'updated with author BUD-03 servers');
                }
                emitOwnBlossomServers();
            }
            // Route to SocialGraph handler (all socialgraph-* subscriptions)
            if (subId.startsWith('socialgraph-') && (event.kind === KIND_CONTACTS || event.kind === 10000)) {
                handleSocialGraphEvent(event);
            }
        });
        // Set up tree root notification callback to notify main thread
        setTreeRootNotifyCallback((npub, treeName, record) => {
            respond({
                type: 'treeRootUpdate',
                npub,
                treeName,
                hash: record.hash,
                key: record.key,
                visibility: record.visibility,
                labels: record.labels,
                updatedAt: record.updatedAt,
                snapshotNhash: record.snapshotNhash,
                encryptedKey: record.encryptedKey,
                keyId: record.keyId,
                selfEncryptedKey: record.selfEncryptedKey,
                selfEncryptedLinkKey: record.selfEncryptedLinkKey,
            });
        });
        // Set up EOSE handler
        setOnEose((subId, status) => {
            respond({ type: 'nostrStatus', subId, status });
            if (status.complete)
                respond({ type: 'eose', subId, status });
        });
        // Initialize media handler with the tree
        initMediaHandler(tree);
        console.log('[Worker] FIPS mesh provider bridge ready');
        // Subscribe to the signed-in user's own BUD-03 kind 10063 Blossom server list
        syncOwnBlossomSubscription(cfg.pubkey);
        emitOwnBlossomServers(true);
        // Initialize SocialGraph with user's pubkey as root
        socialGraph = new SocialGraph(cfg.pubkey);
        console.log('[Worker] SocialGraph initialized with root:', cfg.pubkey.slice(0, 16) + '...');
        // Respond ready immediately so page can render
        respond({ type: 'ready' });
        // Load persisted social graph from IndexedDB, THEN set up subscriptions
        // This ensures we only subscribe for users whose follow lists we don't already have
        const loaded = await loadSocialGraph(cfg.pubkey, lifecycle);
        if (!current())
            return;
        graphBootstrapEligible = loaded === 'missing';
        await configureGraphBootstrap();
        if (!current())
            return;
        if (loaded === 'loaded') {
            notifySocialGraphVersionUpdate();
            console.log('[Worker] Social graph loaded, setting up subscriptions with existing data');
        }
        // Subscribe to kind:3 (contact list) events for social graph
        // Do this AFTER load so we can skip users we already have
        setupSocialGraphSubscription(cfg.pubkey);
        configureGraphCatchup();
    }
    catch (err) {
        const error = getErrorMessage(err);
        respond({ type: 'error', id, error });
    }
}
/**
 * Handle identity change (account switch)
 */
async function handleSetIdentity(id, pubkey, nsec) {
    // Initial app hydration may repeat the credentials supplied to init. Keep the
    // ongoing cache load, permitted seed, and reconciliation owned by that init.
    if (_config?.pubkey === pubkey && _config.nsec === nsec) {
        respond({ type: 'void', id });
        return;
    }
    const lifecycle = ++graphLifecycleGeneration, wasLoading = socialGraphLoading;
    cancelFollowDistanceRefresh();
    stopSocialGraphSubscriptions();
    socialGraphLoading = false;
    graphCatchupGeneration++;
    stopGraphCatchup?.();
    stopGraphCatchup = undefined;
    cancelGraphBootstrap();
    graphBootstrapEligible = false;
    setIdentity(pubkey, nsec);
    clearConversationKeyCache();
    console.log('[Worker] Identity updated:', pubkey.slice(0, 16) + '...');
    if (_config) {
        _config.pubkey = pubkey;
        _config.nsec = nsec;
    }
    // Update SocialGraph root
    await socialGraph.setRoot(pubkey);
    if (lifecycle !== graphLifecycleGeneration)
        return;
    if (wasLoading) {
        await loadSocialGraph(pubkey, lifecycle);
        if (lifecycle !== graphLifecycleGeneration)
            return;
    }
    setupSocialGraphSubscription(pubkey);
    configureGraphCatchup();
    notifySocialGraphVersionUpdate(socialGraphDirty);
    console.log('[Worker] SocialGraph root updated:', pubkey.slice(0, 16) + '...');
    // Reinitialize Blossom with new signer, own kind 10063 subscription, and progress callback
    authorBlossomTracker.setOwnPubkey(pubkey);
    syncOwnBlossomSubscription(pubkey);
    emitOwnBlossomServers(true);
    const effectiveServers = authorBlossomTracker.getEffectiveServers();
    if (effectiveServers.length > 0) {
        blossomStore = createTrackedBlossomStore(effectiveServers);
    }
    else {
        blossomStore = null;
    }
    respond({ type: 'void', id });
}
/**
 * Create Blossom signer using current identity
 */
function createBlossomSigner() {
    return async (event) => {
        const signed = await signEvent({
            kind: event.kind,
            created_at: event.created_at,
            content: event.content,
            tags: event.tags,
        });
        return signed;
    };
}
function createTrackedBlossomStore(servers) {
    return new BlossomStore({
        servers,
        signer: createBlossomSigner(),
        getTimeoutMs: 8_000,
        onUploadProgress: updateBlossomProgress,
        logger: (entry) => {
            blossomBandwidthTracker.apply(entry);
            if (entry.operation === 'get' && !entry.success && entry.error && entry.error !== '404') {
                const now = Date.now();
                if (now - lastBlossomReadErrorNotifyAt >= BLOSSOM_READ_ERROR_NOTIFY_INTERVAL_MS) {
                    lastBlossomReadErrorNotifyAt = now;
                    respond({ type: 'blossomReadError', server: entry.server, error: entry.error });
                }
            }
        },
    });
}
function createBlobRouter(primary) {
    return new BlobRouter([
        {
            id: 'idb',
            read: async (request) => blobReplyFromNullable(await primary.get(request.hash)),
        },
        p2pPeerRoutes,
        {
            id: 'blossom',
            isAvailable: () => !!blossomStore?.getReadServers().length,
            read: async (request, context) => blossomStore
                ? blobReplyFromNullable(await blossomStore.get(request.hash, context?.signal))
                : BLOB_NO_RESULT,
        },
    ], {
        cache: primary,
        requestTimeoutMs: REMOTE_READ_TIMEOUT_MS,
        initialCooldownMs: 500,
        maxCooldownMs: 30_000,
    });
}
/**
 * Concurrent reads of one hash share a single router search, so a block that
 * several readers need at once is looked up and downloaded once.
 */
function readRoutedBlob(router, hash) {
    let reads = sharedBlobReads.get(router);
    if (!reads) {
        reads = new InFlightReads(copyBlobBytes);
        sharedBlobReads.set(router, reads);
    }
    return reads.read(toHex(hash), () => router.get(hash, ['idb']));
}
function createRoutedStore(primary, router) {
    return {
        put: (hash, data) => primary.put(hash, data),
        get: (hash) => readRoutedBlob(router, hash),
        has: (hash) => primary.has(hash),
        delete: (hash) => primary.delete(hash),
    };
}
function emitBlossomBandwidthSnapshot() {
    respond({ type: 'blossomBandwidth', stats: blossomBandwidthTracker.getStats() });
}
async function handleClose(id) {
    graphLifecycleGeneration++;
    cancelFollowDistanceRefresh();
    stopSocialGraphSubscriptions();
    socialGraphLoading = false;
    cancelGraphBootstrap();
    graphBootstrapEligible = false;
    graphCatchupGeneration++;
    stopGraphCatchup?.();
    stopGraphCatchup = undefined;
    // Close event subscriptions and connections
    for (const query of nostrQueries.values())
        query.abort();
    nostrQueries.clear();
    for (const bridge of nostrSourceBridges.values())
        bridge.close();
    nostrSourceBridges.clear();
    await closeNostrRuntime();
    if (socialGraphSaveTimeout)
        clearTimeout(socialGraphSaveTimeout);
    socialGraphSaveTimeout = null;
    await saveSocialGraph();
    // Clear identity
    clearIdentity();
    clearConversationKeyCache();
    // Clear caches
    clearMemoryCache();
    store?.close();
    store = null;
    blobRouter = null;
    tree = null;
    blossomStore = null;
    treeRootSubscriptionRefs.clear();
    ownBlossomSubscribedPubkey = null;
    lastEmittedOwnBlossomServersHash = '';
    blossomUploadListeners.clear();
    authorBlossomTracker.reset();
    p2pPeerRoutes.setEnabled(false);
    blossomBandwidthTracker.reset();
    _config = null;
    respond({ type: 'void', id });
}
// ============================================================================
// Store Handlers (low-level)
// ============================================================================
async function handleGet(id, hash) {
    if (!blobRouter) {
        respond({ type: 'result', id, error: 'Store not initialized' });
        return;
    }
    const data = await readRoutedBlob(blobRouter, hash);
    if (data) {
        const transferableData = cloneTransferableBytes(data);
        respondWithTransfer({ type: 'result', id, data: transferableData }, [transferableData.buffer]);
    }
    else {
        respond({ type: 'result', id, data: undefined });
    }
}
async function handlePut(id, hash, data) {
    if (!store) {
        respond({ type: 'bool', id, value: false, error: 'Store not initialized' });
        return;
    }
    const success = await store.put(hash, data);
    respond({ type: 'bool', id, value: success });
    // Trigger eviction check (debounced) after successful put
    if (success) {
        runEvictionCheck();
    }
    // Fire-and-forget push to blossom (don't await - optimistic upload)
    if (blossomStore && success) {
        blossomStore.put(hash, data).catch((err) => {
            const hashHex = Array.from(hash.slice(0, 8)).map(b => b.toString(16).padStart(2, '0')).join('');
            console.warn(`[Worker] Blossom upload failed for ${hashHex}...:`, err instanceof Error ? err.message : err);
            respond({ type: 'blossomUploadError', hash: hashHex, error: getErrorMessage(err) });
        });
    }
}
async function handleHas(id, hash) {
    if (!store) {
        respond({ type: 'bool', id, value: false, error: 'Store not initialized' });
        return;
    }
    const exists = await store.has(hash);
    respond({ type: 'bool', id, value: exists });
}
async function handleDelete(id, hash) {
    if (!store) {
        respond({ type: 'bool', id, value: false, error: 'Store not initialized' });
        return;
    }
    const success = await store.delete(hash);
    respond({ type: 'bool', id, value: success });
}
// ============================================================================
// Tree Handlers (high-level)
// ============================================================================
async function handleReadFile(id, cid) {
    if (!tree) {
        respond({ type: 'result', id, error: 'Tree not initialized' });
        return;
    }
    try {
        const data = await tree.readFile(cid);
        if (data) {
            const transferableData = cloneTransferableBytes(data);
            respondWithTransfer({ type: 'result', id, data: transferableData }, [transferableData.buffer]);
        }
        else {
            respond({ type: 'result', id, error: 'File not found' });
        }
    }
    catch (err) {
        respond({ type: 'result', id, error: getErrorMessage(err) });
    }
}
async function handleReadFileRange(id, cid, start, end) {
    if (!tree) {
        respond({ type: 'result', id, error: 'Tree not initialized' });
        return;
    }
    try {
        const data = await tree.readFileRange(cid, start, end);
        if (data) {
            const transferableData = cloneTransferableBytes(data);
            respondWithTransfer({ type: 'result', id, data: transferableData }, [transferableData.buffer]);
        }
        else {
            respond({ type: 'result', id, error: 'File not found' });
        }
    }
    catch (err) {
        respond({ type: 'result', id, error: getErrorMessage(err) });
    }
}
async function handleReadFileStream(id, cid) {
    if (!tree) {
        respond({ type: 'streamChunk', id, chunk: new Uint8Array(0), done: true });
        return;
    }
    try {
        for await (const chunk of tree.readFileStream(cid)) {
            const transferableChunk = cloneTransferableBytes(chunk);
            respondWithTransfer({ type: 'streamChunk', id, chunk: transferableChunk, done: false }, [transferableChunk.buffer]);
        }
        // Signal completion
        respond({ type: 'streamChunk', id, chunk: new Uint8Array(0), done: true });
    }
    catch (err) {
        respond({ type: 'error', id, error: getErrorMessage(err) });
    }
}
async function handleWriteFile(id, parentCid, path, data) {
    if (!tree) {
        respond({ type: 'cid', id, error: 'Tree not initialized' });
        return;
    }
    try {
        // Parse path to get directory path and filename
        const parts = path.split('/').filter(Boolean);
        const fileName = parts.pop();
        if (!fileName) {
            respond({ type: 'cid', id, error: 'Invalid path' });
            return;
        }
        // First, create a file CID from the data
        const fileResult = await tree.putFile(data);
        const fileCid = fileResult.cid;
        // If no parent, just return the file CID (no directory structure)
        if (!parentCid) {
            respond({ type: 'cid', id, cid: fileCid });
            return;
        }
        // Add the file to the parent directory
        const newRootCid = await tree.setEntry(parentCid, parts, fileName, fileCid, data.length, 1 // LinkType.File
        );
        respond({ type: 'cid', id, cid: newRootCid });
    }
    catch (err) {
        respond({ type: 'cid', id, error: getErrorMessage(err) });
    }
}
async function handleDeleteFile(id, parentCid, path) {
    if (!tree) {
        respond({ type: 'cid', id, error: 'Tree not initialized' });
        return;
    }
    try {
        // Parse path to get directory path and filename
        const parts = path.split('/').filter(Boolean);
        const fileName = parts.pop();
        if (!fileName) {
            respond({ type: 'cid', id, error: 'Invalid path' });
            return;
        }
        const newCid = await tree.removeEntry(parentCid, parts, fileName);
        respond({ type: 'cid', id, cid: newCid });
    }
    catch (err) {
        respond({ type: 'cid', id, error: getErrorMessage(err) });
    }
}
async function handleListDir(id, cidArg) {
    if (!tree) {
        respond({ type: 'dirListing', id, error: 'Tree not initialized' });
        return;
    }
    try {
        const entries = await tree.listDirectory(cidArg);
        const dirEntries = entries.map((entry) => ({
            name: entry.name,
            isDir: entry.type === 2, // LinkType.Dir
            size: entry.size,
            cid: entry.cid,
        }));
        respond({ type: 'dirListing', id, entries: dirEntries });
    }
    catch (err) {
        respond({ type: 'dirListing', id, error: getErrorMessage(err) });
    }
}
async function handleResolveRoot(id, npub, path) {
    try {
        const resolved = await resolveRootPath(tree, npub, path);
        respond({ type: 'cid', id, cid: resolved ?? undefined });
    }
    catch (err) {
        respond({ type: 'cid', id, error: getErrorMessage(err) });
    }
}
async function handleSetTreeRootCache(message) {
    const { id, npub, treeName, hash, key, visibility, source, updatedAt } = message;
    try {
        if (source !== undefined && source !== 'local-write' && source !== 'remote') {
            throw new Error('Invalid tree root cache source');
        }
        if ((source === 'remote' || updatedAt !== undefined)
            && (updatedAt === undefined || !Number.isSafeInteger(updatedAt) || updatedAt < 0)) {
            throw new Error('Tree root cache requires a nonnegative integer timestamp');
        }
        await setCachedRoot(npub, treeName, { hash, key }, visibility, {
            updatedAt,
            labels: message.labels,
            encryptedKey: message.encryptedKey,
            keyId: message.keyId,
            selfEncryptedKey: message.selfEncryptedKey,
            selfEncryptedLinkKey: message.selfEncryptedLinkKey,
            // Local writes remain authoritative for immediate reads. Hydrating a
            // remote root must retain its event time and normal replacement order.
            force: source !== 'remote',
        });
        respond({ type: 'void', id });
    }
    catch (err) {
        respond({ type: 'void', id, error: getErrorMessage(err) });
    }
}
async function handleGetTreeRootInfo(id, npub, treeName) {
    try {
        const cached = await getCachedRootInfo(npub, treeName);
        if (!cached) {
            respond({ type: 'treeRootInfo', id });
            return;
        }
        respond({
            type: 'treeRootInfo',
            id,
            record: {
                hash: cached.hash,
                key: cached.key,
                visibility: cached.visibility,
                labels: cached.labels,
                updatedAt: cached.updatedAt,
                snapshotNhash: cached.snapshotNhash,
                encryptedKey: cached.encryptedKey,
                keyId: cached.keyId,
                selfEncryptedKey: cached.selfEncryptedKey,
                selfEncryptedLinkKey: cached.selfEncryptedLinkKey,
            },
        });
    }
    catch (err) {
        respond({ type: 'treeRootInfo', id, error: getErrorMessage(err) });
    }
}
async function handleMergeTreeRootKey(id, npub, treeName, hash, key) {
    try {
        const merged = await mergeCachedRootKey(npub, treeName, hash, key);
        respond({ type: 'bool', id, value: merged });
    }
    catch (err) {
        respond({ type: 'bool', id, value: false, error: getErrorMessage(err) });
    }
}
async function handleSubscribeTreeRoots(id, pubkey) {
    try {
        const normalized = normalizePubkey(pubkey);
        if (!normalized) {
            respond({ type: 'void', id, error: 'Invalid pubkey' });
            return;
        }
        const count = treeRootSubscriptionRefs.get(normalized) ?? 0;
        treeRootSubscriptionRefs.set(normalized, count + 1);
        if (count === 0) {
            const update = authorBlossomTracker.activateAuthor(normalized);
            if (update.changed) {
                applyEffectiveBlossomServers(update.effectiveServers, 'updated with cached author BUD-03 servers');
            }
            subscribeToTreeRoots(normalized, {
                includeBlossomServerList: authorBlossomTracker.isEnabled(),
            });
        }
        respond({ type: 'void', id });
    }
    catch (err) {
        respond({ type: 'void', id, error: getErrorMessage(err) });
    }
}
async function handleUnsubscribeTreeRoots(id, pubkey) {
    try {
        const normalized = normalizePubkey(pubkey);
        if (!normalized) {
            respond({ type: 'void', id, error: 'Invalid pubkey' });
            return;
        }
        const count = treeRootSubscriptionRefs.get(normalized);
        if (!count) {
            respond({ type: 'void', id });
            return;
        }
        if (count <= 1) {
            treeRootSubscriptionRefs.delete(normalized);
            unsubscribeFromTreeRoots(normalized);
            const update = authorBlossomTracker.deactivateAuthor(normalized);
            if (update.changed) {
                applyEffectiveBlossomServers(update.effectiveServers, 'updated after unsubscribing author');
            }
        }
        else {
            treeRootSubscriptionRefs.set(normalized, count - 1);
        }
        respond({ type: 'void', id });
    }
    catch (err) {
        respond({ type: 'void', id, error: getErrorMessage(err) });
    }
}
function normalizePubkey(pubkey) {
    if (pubkey.startsWith('npub1')) {
        try {
            const decoded = nip19.decode(pubkey);
            if (decoded.type !== 'npub')
                return null;
            return decoded.data;
        }
        catch {
            return null;
        }
    }
    if (pubkey.length === 64) {
        return pubkey;
    }
    return null;
}
// ============================================================================
// Nostr Handlers
// ============================================================================
async function handleSubscribe(id, filters) {
    try {
        // Use the request id as the subscription id
        nostrSubscribe(id, filters);
        respond({ type: 'void', id });
    }
    catch (err) {
        respond({ type: 'void', id, error: getErrorMessage(err) });
    }
}
async function handleUnsubscribe(id, subId) {
    try {
        nostrUnsubscribe(subId);
        respond({ type: 'void', id });
    }
    catch (err) {
        respond({ type: 'void', id, error: getErrorMessage(err) });
    }
}
async function handlePublish(id, event) {
    try {
        const receipt = await nostrPublish(event);
        respond({ type: 'void', id, receipt });
    }
    catch (err) {
        respond({ type: 'void', id, error: getErrorMessage(err) });
    }
}
// ============================================================================
// Stats Handlers
// ============================================================================
async function handleGetPeerStats(id) {
    if (p2pBridge.isEnabled()) {
        const peerIds = await p2pPeerRoutes.peerList();
        respond({
            type: 'peerStats',
            id,
            stats: peerIds.map((peerId) => ({
                peerId,
                pubkey: peerId,
                connected: true,
                pool: 'other',
                requestsSent: 0,
                requestsReceived: 0,
                responsesSent: 0,
                responsesReceived: 0,
                bytesSent: 0,
                bytesReceived: 0,
                forwardedRequests: 0,
                forwardedResolved: 0,
                forwardedSuppressed: 0,
            })),
        });
        return;
    }
    respond({ type: 'peerStats', id, stats: [] });
}
async function handleGetRelayStats(id) {
    try {
        const stats = getNostrRelayStats();
        respond({ type: 'relayStats', id, stats });
    }
    catch {
        respond({ type: 'relayStats', id, stats: [] });
    }
}
async function handleGetStorageStats(id) {
    try {
        if (!store) {
            respond({ type: 'storageStats', id, items: 0, bytes: 0 });
            return;
        }
        const { count: items, bytes } = await store.getStats();
        respond({ type: 'storageStats', id, items, bytes });
    }
    catch (e) {
        console.error('[Worker] getStorageStats error:', e);
        respond({ type: 'storageStats', id, items: 0, bytes: 0 });
    }
}
// ============================================================================
// SocialGraph Handlers
// ============================================================================
async function changeSocialGraphRoot(pubkey) {
    if (pubkey === socialGraph.getRoot())
        return true;
    const lifecycle = ++graphLifecycleGeneration, wasLoading = socialGraphLoading;
    cancelFollowDistanceRefresh();
    stopSocialGraphSubscriptions();
    socialGraphLoading = false;
    cancelGraphBootstrap();
    graphBootstrapEligible = false;
    graphCatchupGeneration++;
    stopGraphCatchup?.();
    stopGraphCatchup = undefined;
    await socialGraph.setRoot(pubkey);
    if (lifecycle !== graphLifecycleGeneration)
        return false;
    // A root change during the initial read replaces only that pending read.
    // Existing cache ownership/conflict state is otherwise left untouched.
    if (wasLoading) {
        await loadSocialGraph(pubkey, lifecycle);
        if (lifecycle !== graphLifecycleGeneration)
            return false;
    }
    setupSocialGraphSubscription(pubkey);
    configureGraphCatchup();
    notifySocialGraphVersionUpdate(socialGraphDirty);
    return true;
}
async function handleInitSocialGraph(id, rootPubkey) {
    try {
        if (rootPubkey && !await changeSocialGraphRoot(rootPubkey))
            return;
        const size = socialGraph.size().users;
        respond({ type: 'socialGraphInit', id, version: socialGraphVersion, size });
    }
    catch (err) {
        respond({ type: 'socialGraphInit', id, version: 0, size: 0, error: getErrorMessage(err) });
    }
}
async function handleSetSocialGraphRoot(id, pubkey) {
    try {
        if (!await changeSocialGraphRoot(pubkey))
            return;
        respond({ type: 'void', id });
    }
    catch (err) {
        respond({ type: 'void', id, error: getErrorMessage(err) });
    }
}
function handleSocialGraphEvents(id, events) {
    try {
        let changed = false;
        for (const event of events) {
            if (socialGraph.handleEvent(event))
                changed = true;
        }
        if (changed) {
            notifySocialGraphVersionUpdate();
            scheduleFollowDistanceRefresh();
        }
        respond({ type: 'void', id });
    }
    catch (err) {
        respond({ type: 'void', id, error: getErrorMessage(err) });
    }
}
const MAX_INCOMING_SOCIAL_GRAPH_BYTES = 16 * 1024 * 1024;
const HEX_64_RE = /^[0-9a-f]{64}$/i;
async function sha256HexBytes(bytes) {
    const copy = new Uint8Array(bytes.byteLength);
    copy.set(bytes);
    const digest = await crypto.subtle.digest('SHA-256', copy.buffer);
    return toHex(new Uint8Array(digest));
}
async function handleMergeSocialGraphSnapshot(id, accountPubkey, rawBytes, graphRoot, expectedSha256) {
    const normalizedAccount = typeof accountPubkey === 'string' && HEX_64_RE.test(accountPubkey)
        ? accountPubkey.toLowerCase()
        : '';
    const cfg = _config;
    const lifecycle = graphLifecycleGeneration;
    const isStillCurrent = () => Boolean(normalizedAccount)
        && lifecycle === graphLifecycleGeneration
        && _config === cfg
        && cfg !== null
        && cfg.pubkey.toLowerCase() === normalizedAccount;
    if (!isStillCurrent()) {
        respond({
            type: 'socialGraphMerged',
            id,
            merged: false,
            persisted: false,
            version: socialGraphVersion,
            size: socialGraph.size().users,
            reason: 'account_mismatch',
        });
        return;
    }
    const bytes = rawBytes instanceof Uint8Array
        ? rawBytes
        : rawBytes instanceof ArrayBuffer
            ? new Uint8Array(rawBytes)
            : null;
    if (!bytes || bytes.byteLength === 0 || bytes.byteLength > MAX_INCOMING_SOCIAL_GRAPH_BYTES) {
        respond({
            type: 'socialGraphMerged',
            id,
            merged: false,
            persisted: false,
            version: socialGraphVersion,
            size: socialGraph.size().users,
            reason: 'invalid_snapshot',
            error: 'Incoming social graph snapshot is empty or exceeds size bounds',
        });
        return;
    }
    try {
        if (expectedSha256 !== undefined) {
            if (typeof expectedSha256 !== 'string' || !HEX_64_RE.test(expectedSha256)) {
                respond({
                    type: 'socialGraphMerged',
                    id,
                    merged: false,
                    persisted: false,
                    version: socialGraphVersion,
                    size: socialGraph.size().users,
                    reason: 'invalid_snapshot',
                    error: 'Invalid expected SHA-256 digest',
                });
                return;
            }
            const actualSha256 = await sha256HexBytes(bytes);
            if (actualSha256 !== expectedSha256.toLowerCase()) {
                respond({
                    type: 'socialGraphMerged',
                    id,
                    merged: false,
                    persisted: false,
                    version: socialGraphVersion,
                    size: socialGraph.size().users,
                    reason: 'invalid_snapshot',
                    error: 'Incoming social graph snapshot digest mismatch',
                });
                return;
            }
        }
        if (socialGraphLoadPromise) {
            await socialGraphLoadPromise;
        }
        if (!isStillCurrent()) {
            respond({
                type: 'socialGraphMerged',
                id,
                merged: false,
                persisted: false,
                version: socialGraphVersion,
                size: socialGraph.size().users,
                reason: 'account_mismatch',
            });
            return;
        }
        if (graphPersistenceBlocked) {
            respond({
                type: 'socialGraphMerged',
                id,
                merged: false,
                persisted: false,
                version: socialGraphVersion,
                size: socialGraph.size().users,
                reason: 'storage_unavailable',
            });
            return;
        }
        if (socialGraphSaveTimeout) {
            clearTimeout(socialGraphSaveTimeout);
            socialGraphSaveTimeout = null;
        }
        if (socialGraphSavePromise) {
            await socialGraphSavePromise;
        }
        if (!isStillCurrent()) {
            respond({
                type: 'socialGraphMerged',
                id,
                merged: false,
                persisted: false,
                version: socialGraphVersion,
                size: socialGraph.size().users,
                reason: 'account_mismatch',
            });
            return;
        }
        if (graphPersistenceBlocked) {
            respond({
                type: 'socialGraphMerged',
                id,
                merged: false,
                persisted: false,
                version: socialGraphVersion,
                size: socialGraph.size().users,
                reason: 'storage_unavailable',
            });
            return;
        }
        const incomingRoot = typeof graphRoot === 'string' && HEX_64_RE.test(graphRoot)
            ? graphRoot.toLowerCase()
            : normalizedAccount;
        let incoming;
        try {
            incoming = await SocialGraph.fromBinary(incomingRoot, bytes);
        }
        catch (err) {
            respond({
                type: 'socialGraphMerged',
                id,
                merged: false,
                persisted: false,
                version: socialGraphVersion,
                size: socialGraph.size().users,
                reason: 'invalid_snapshot',
                error: getErrorMessage(err),
            });
            return;
        }
        if (!isStillCurrent()) {
            respond({
                type: 'socialGraphMerged',
                id,
                merged: false,
                persisted: false,
                version: socialGraphVersion,
                size: socialGraph.size().users,
                reason: 'account_mismatch',
            });
            return;
        }
        const expected = expectedGraphRow;
        const savedRow = await socialGraphDB.socialGraph.get('main');
        if (!isStillCurrent()) {
            respond({
                type: 'socialGraphMerged',
                id,
                merged: false,
                persisted: false,
                version: socialGraphVersion,
                size: socialGraph.size().users,
                reason: 'account_mismatch',
            });
            return;
        }
        if (expected !== expectedGraphRow || !sameGraphRow(savedRow)) {
            respond({
                type: 'socialGraphMerged',
                id,
                merged: false,
                persisted: false,
                version: socialGraphVersion,
                size: socialGraph.size().users,
                reason: 'storage_unavailable',
            });
            return;
        }
        const localRoot = socialGraph.getRoot();
        const local = savedRow !== undefined
            ? await SocialGraph.fromBinary(localRoot, savedRow.data)
            : new SocialGraph(localRoot);
        if (!isStillCurrent()) {
            respond({
                type: 'socialGraphMerged',
                id,
                merged: false,
                persisted: false,
                version: socialGraphVersion,
                size: socialGraph.size().users,
                reason: 'account_mismatch',
            });
            return;
        }
        let mergedMemoryVersion = socialGraphVersion;
        if (socialGraph.size().follows || socialGraph.size().mutes) {
            await local.merge(socialGraph);
        }
        if (!isStillCurrent()) {
            respond({
                type: 'socialGraphMerged',
                id,
                merged: false,
                persisted: false,
                version: socialGraphVersion,
                size: socialGraph.size().users,
                reason: 'account_mismatch',
            });
            return;
        }
        await local.merge(incoming);
        if (!isStillCurrent()) {
            respond({
                type: 'socialGraphMerged',
                id,
                merged: false,
                persisted: false,
                version: socialGraphVersion,
                size: socialGraph.size().users,
                reason: 'account_mismatch',
            });
            return;
        }
        if (socialGraphVersion !== mergedMemoryVersion) {
            mergedMemoryVersion = socialGraphVersion;
            await local.merge(socialGraph);
            if (!isStillCurrent()) {
                respond({
                    type: 'socialGraphMerged',
                    id,
                    merged: false,
                    persisted: false,
                    version: socialGraphVersion,
                    size: socialGraph.size().users,
                    reason: 'account_mismatch',
                });
                return;
            }
        }
        const mergedBytes = await local.toBinary();
        if (!isStillCurrent()) {
            respond({
                type: 'socialGraphMerged',
                id,
                merged: false,
                persisted: false,
                version: socialGraphVersion,
                size: socialGraph.size().users,
                reason: 'account_mismatch',
            });
            return;
        }
        const next = { id: 'main', data: mergedBytes, updatedAt: Date.now() };
        const saved = await socialGraphDB.transaction('rw', socialGraphDB.socialGraph, async () => {
            const row = await socialGraphDB.socialGraph.get('main');
            if (!isStillCurrent() || graphPersistenceBlocked || expected !== expectedGraphRow)
                return false;
            if (!sameGraphRow(row))
                return false;
            await socialGraphDB.socialGraph.put(next);
            return true;
        });
        if (!saved || !isStillCurrent()) {
            respond({
                type: 'socialGraphMerged',
                id,
                merged: false,
                persisted: false,
                version: socialGraphVersion,
                size: socialGraph.size().users,
                reason: isStillCurrent() ? 'storage_unavailable' : 'account_mismatch',
            });
            return;
        }
        cancelGraphBootstrap();
        graphBootstrapEligible = false;
        socialGraph = local;
        expectedGraphRow = { data: mergedBytes.slice(), updatedAt: next.updatedAt };
        socialGraphDirty = socialGraphVersion !== mergedMemoryVersion;
        notifySocialGraphVersionUpdate(false);
        respond({
            type: 'socialGraphMerged',
            id,
            merged: true,
            persisted: true,
            version: socialGraphVersion,
            size: socialGraph.size().users,
        });
    }
    catch (err) {
        respond({
            type: 'socialGraphMerged',
            id,
            merged: false,
            persisted: false,
            version: socialGraphVersion,
            size: socialGraph.size().users,
            reason: 'invalid_snapshot',
            error: getErrorMessage(err),
        });
    }
}
function handleGetFollowDistance(id, pubkey) {
    try {
        const distance = socialGraph.getFollowDistance(pubkey);
        respond({ type: 'followDistance', id, distance });
    }
    catch (err) {
        respond({ type: 'followDistance', id, distance: 1000, error: getErrorMessage(err) });
    }
}
function handleIsFollowing(id, follower, followed) {
    try {
        const result = socialGraph.isFollowing(follower, followed);
        respond({ type: 'isFollowingResult', id, result });
    }
    catch (err) {
        respond({ type: 'isFollowingResult', id, result: false, error: getErrorMessage(err) });
    }
}
function handleGetFollowsList(id, pubkey) {
    try {
        const follows = socialGraph.getFollowedByUser(pubkey);
        respond({ type: 'pubkeyList', id, pubkeys: Array.from(follows) });
    }
    catch (err) {
        respond({ type: 'pubkeyList', id, pubkeys: [], error: getErrorMessage(err) });
    }
}
function handleGetFollowers(id, pubkey) {
    try {
        const followers = socialGraph.getFollowersByUser(pubkey);
        respond({ type: 'pubkeyList', id, pubkeys: Array.from(followers) });
    }
    catch (err) {
        respond({ type: 'pubkeyList', id, pubkeys: [], error: getErrorMessage(err) });
    }
}
function handleGetFollowedByFriends(id, pubkey) {
    try {
        const friendsFollowing = socialGraph.followedByFriends(pubkey);
        respond({ type: 'pubkeyList', id, pubkeys: Array.from(friendsFollowing) });
    }
    catch (err) {
        respond({ type: 'pubkeyList', id, pubkeys: [], error: getErrorMessage(err) });
    }
}
function handleGetSocialGraphSize(id) {
    try {
        const size = socialGraph.size().users;
        respond({ type: 'socialGraphSize', id, size });
    }
    catch (err) {
        respond({ type: 'socialGraphSize', id, size: 0, error: getErrorMessage(err) });
    }
}
/**
 * Fetch a user's follow list when visiting their profile.
 * Only fetches if we don't already have their follow list.
 */
function handleFetchUserFollows(id, pubkey) {
    try {
        if (!pubkey || pubkey.length !== 64) {
            respond({ type: 'ack', id });
            return;
        }
        // Check if we already have their follow list
        const existingCreatedAt = socialGraph.getFollowListCreatedAt(pubkey);
        if (existingCreatedAt !== undefined) {
            respond({ type: 'ack', id });
            return;
        }
        // Subscribe to their kind:3 event
        if (!subscribedPubkeys.has(pubkey)) {
            subscribedPubkeys.add(pubkey);
            nostrSubscribe(`socialgraph-profile-${pubkey.slice(0, 8)}`, [{
                    kinds: [KIND_CONTACTS],
                    authors: [pubkey],
                }]);
        }
        respond({ type: 'ack', id });
    }
    catch (err) {
        respond({ type: 'ack', id, error: getErrorMessage(err) });
    }
}
// Track which pubkeys we've fetched followers for
const fetchedFollowersPubkeys = new Set();
/**
 * Fetch users who follow a given pubkey (for profile views)
 * Subscribes to recent kind:3 events with #p tag mentioning this user
 */
function handleFetchUserFollowers(id, pubkey) {
    try {
        if (!pubkey || pubkey.length !== 64) {
            respond({ type: 'ack', id });
            return;
        }
        // Only fetch once per pubkey per session
        if (fetchedFollowersPubkeys.has(pubkey)) {
            respond({ type: 'ack', id });
            return;
        }
        // Check if we already have some followers data (>10 means we likely have enough)
        const existingFollowers = socialGraph.followerCount(pubkey);
        if (existingFollowers > 10) {
            respond({ type: 'ack', id });
            return;
        }
        fetchedFollowersPubkeys.add(pubkey);
        // Subscribe to recent kind:3 events that mention this user
        // Limit to 100 to avoid overwhelming the connection
        nostrSubscribe(`socialgraph-followers-${pubkey.slice(0, 8)}`, [{
                kinds: [KIND_CONTACTS],
                '#p': [pubkey],
                limit: 100,
            }]);
        respond({ type: 'ack', id });
    }
    catch (err) {
        respond({ type: 'ack', id, error: getErrorMessage(err) });
    }
}
// ============================================================================
// SocialGraph Subscription
// ============================================================================
// Track which pubkeys we've already subscribed to for follow lists
const subscribedPubkeys = new Set();
// Maximum total users in social graph before stopping crawl
const MAX_SOCIAL_GRAPH_SIZE = 10000;
/**
 * Handle incoming SocialGraph event (kind:3)
 */
function handleSocialGraphEvent(event) {
    const rootPubkey = socialGraph.getRoot();
    if (socialGraph.handleEvent(event, true)) {
        if (event.kind === 10000) {
            notifySocialGraphVersionUpdate();
            return;
        }
        // If this is the root user's contact list, subscribe to kind:3 from their follows.
        if (event.pubkey === rootPubkey) {
            try {
                const follows = socialGraph.getFollowedByUser(rootPubkey);
                // Subscribe to kind:3 from root's follows (depth 1)
                subscribeToFollowsContactLists(Array.from(follows), 1);
                // If user has few follows, also use bootstrap user's follows
                if (follows.size < 5 && rootPubkey !== DEFAULT_BOOTSTRAP_PUBKEY) {
                    const bootstrapFollows = socialGraph.getFollowedByUser(DEFAULT_BOOTSTRAP_PUBKEY);
                    if (bootstrapFollows.size > 0) {
                        subscribeToFollowsContactLists(Array.from(bootstrapFollows), 1);
                    }
                }
            }
            catch (err) {
                console.warn('[Worker] Error getting follows for root:', err);
            }
        }
        else {
            // For non-root users at depth 1, subscribe to their follows (depth 2)
            // But only if graph isn't already at max size
            if (socialGraph.size().users < MAX_SOCIAL_GRAPH_SIZE) {
                try {
                    const distance = socialGraph.getFollowDistance(event.pubkey);
                    if (distance === 1) {
                        const theirFollows = socialGraph.getFollowedByUser(event.pubkey);
                        subscribeToFollowsContactLists(Array.from(theirFollows), 2);
                    }
                }
                catch (err) {
                    console.warn('[Worker] Error getting follows for user:', event.pubkey.slice(0, 16), err);
                }
            }
        }
        notifySocialGraphVersionUpdate();
        scheduleFollowDistanceRefresh();
    }
}
/**
 * Subscribe to kind:3 contact lists from a set of pubkeys
 * Only subscribes for users whose follow list we don't already have (getFollowedByUser returns empty)
 */
function subscribeToFollowsContactLists(pubkeys, depth) {
    // Don't subscribe while still loading from IndexedDB
    if (socialGraphLoading) {
        return;
    }
    // Stop crawling if graph is already large enough
    const currentSize = socialGraph.size().users;
    if (currentSize >= MAX_SOCIAL_GRAPH_SIZE) {
        return;
    }
    const remainingCapacity = MAX_SOCIAL_GRAPH_SIZE - currentSize;
    const newPubkeys = [];
    for (const pk of pubkeys) {
        if (subscribedPubkeys.has(pk))
            continue;
        if (newPubkeys.length >= remainingCapacity)
            break;
        // Only fetch if we do not already have the follow list cached locally.
        try {
            const existingFollows = socialGraph.getFollowedByUser(pk);
            if (existingFollows.size > 0) {
                subscribedPubkeys.add(pk); // Mark as "done" so we don't check again
                continue;
            }
        }
        catch {
            // Invalid pubkey in graph, skip
            continue;
        }
        subscribedPubkeys.add(pk);
        newPubkeys.push(pk);
    }
    if (newPubkeys.length > 0) {
        console.log(`[Worker] Subscribing to kind:3 from ${newPubkeys.length} missing pubkeys at depth ${depth} (graph size: ${currentSize})`);
        // Subscribe in batches to avoid overwhelming relays
        const batchSize = 50;
        for (let i = 0; i < newPubkeys.length; i += batchSize) {
            const batch = newPubkeys.slice(i, i + batchSize);
            const id = `socialgraph-depth${depth}-${i}`;
            rootGraphSubscriptions.add(id);
            nostrSubscribe(id, [{
                    kinds: [KIND_CONTACTS, 10000],
                    authors: batch,
                }]);
        }
    }
}
/**
 * Subscribe to kind:3 contact list events for social graph
 */
function setupSocialGraphSubscription(rootPubkey) {
    stopSocialGraphSubscriptions();
    if (!rootPubkey || rootPubkey.length !== 64) {
        console.warn('[Worker] Invalid pubkey for social graph subscription:', rootPubkey);
        return;
    }
    // Clear previous subscriptions tracking when root changes
    subscribedPubkeys.clear();
    subscribedPubkeys.add(rootPubkey);
    // NOTE: Don't call setOnEvent here - use the unified handler set up in handleInit
    // Check if we already have the root user's follows
    const rootFollows = socialGraph.getFollowedByUser(rootPubkey);
    const hasRootFollows = rootFollows.size > 0;
    // Keep root and nearby public opinions live even when a cached list exists.
    {
        const authors = [rootPubkey, ...Array.from(rootFollows).slice(0, 64)];
        if (!hasRootFollows && rootPubkey !== DEFAULT_BOOTSTRAP_PUBKEY) {
            authors.push(DEFAULT_BOOTSTRAP_PUBKEY);
            subscribedPubkeys.add(DEFAULT_BOOTSTRAP_PUBKEY);
        }
        rootGraphSubscriptions.add('socialgraph-contacts');
        nostrSubscribe('socialgraph-contacts', [{
                kinds: [KIND_CONTACTS, 10000],
                authors,
            }]);
    }
    console.log('[Worker] Subscribed to kind:3 events for social graph');
}
//# sourceMappingURL=worker.js.map