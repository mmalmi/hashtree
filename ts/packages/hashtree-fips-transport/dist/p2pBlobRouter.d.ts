import { type Hash, type Store } from '@hashtree/core';
import type { PeerResourceBudget } from './peerResourceBudget.js';
export declare const DEFAULT_P2P_BLOB_HTL = 4;
export interface P2PBlobRouterOptions {
    localStore: Store;
    getConnectedPeerIds: () => readonly string[] | Promise<readonly string[]>;
    fetchFromPeer: (hashHex: string, peerId: string, htl: number, signal?: AbortSignal) => Promise<Uint8Array | null>;
    /** Optional authorized local blob reader used by inbound `serveBlob` before forwarding. */
    readLocalBlob?: (hash: Hash, peerId: string, signal: AbortSignal) => Promise<Uint8Array | null>;
    cacheMaxBytes?: number;
    maxForwardConcurrency?: number;
    maxHtl?: number;
    /** Skip localStore.put() on local fetches when the caller already persists verified blobs. */
    skipLocalCacheWrite?: boolean;
    /** Optional tiered per-peer resource budget for forwarding admission & queue priority. */
    peerResourceBudget?: PeerResourceBudget;
}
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
export declare class P2PBlobRouter {
    private readonly localStore;
    private readonly readLocalBlob?;
    private readonly getConnectedPeerIds;
    private readonly fetchFromPeer;
    private readonly cacheMaxBytes;
    private readonly maxForwardConcurrency;
    private readonly maxHtl;
    private readonly skipLocalCacheWrite;
    private readonly peerResourceBudget?;
    private readonly cache;
    private cacheBytes;
    private readonly peerScores;
    private readonly forwardPeers;
    private readonly inFlight;
    private readonly forwardWaiters;
    private latestHintPeer;
    private latestHintAt;
    private hintConsecutiveMisses;
    private activeForwards;
    private closed;
    readonly cachedStore: Store;
    constructor(options: P2PBlobRouterOptions);
    /** Record a peer that recently delivered a fresh root or content announcement. */
    observePeerHint(peerId: string | undefined): void;
    /** Fetch a blob via explicit peer passthrough or adaptive hint-guided mesh routing. */
    fetch(hashHex: string, peerId?: string, htl?: number, signal?: AbortSignal): Promise<Uint8Array | null>;
    /** Serve an inbound FIPS blob request from RAM/store, safe coalescing, or bounded forwarding. */
    serveBlob(hash: Hash, fromPeerId: string, signal: AbortSignal, incomingHtl: number): Promise<Uint8Array | null>;
    close(): void;
    private acquireForwardSlot;
    private releaseForwardSlot;
    private drainForwardWaiters;
    private getCached;
    private getLocal;
    private putCache;
    private deleteCache;
    private activeHintPeer;
    private isKnownForwardPeer;
    private scorePeerBase;
    private scorePeer;
    private recordOutcome;
    private orderPeers;
    private fetchWave;
    private runLocalFetch;
    private fetchLocalThenForward;
    private runForwardFetch;
    private fetchCoalesced;
    private awaitInFlight;
}
//# sourceMappingURL=p2pBlobRouter.d.ts.map