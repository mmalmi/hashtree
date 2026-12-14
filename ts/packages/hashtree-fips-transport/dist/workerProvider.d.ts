import { type Hash, type Store } from '@hashtree/core';
import type { FipsDatagramEndpoint } from '@fips/tcp';
import type { PayingPeerChecker, PeerResourceBudget, PeerResourcePolicy } from './peerResourceBudget.js';
import { TcpBlobTransport } from './tcpBlobTransport.js';
export declare const HASHTREE_BLOB_CAPABILITY = "hashtree.blob/1";
export interface FipsBlobRoute {
    peerId: string;
    htl: number;
    priority?: number;
}
export interface FipsCapabilityAdvertisement {
    peerId: string;
    capabilities: readonly {
        name: string;
        fspPort?: number;
        priority?: number;
    }[];
}
export type FipsBlobRouteSource = (() => readonly FipsBlobRoute[] | Promise<readonly FipsBlobRoute[]>) | readonly FipsBlobRoute[];
export interface HashtreeWorkerP2PProvider {
    fetch(hashHex: string, peerId?: string, htl?: number, signal?: AbortSignal): Promise<Uint8Array | null>;
    listPeerIds(): string[] | Promise<string[]>;
}
export type FipsWorkerNode = FipsDatagramEndpoint;
export interface FipsWorkerP2PProviderOptions {
    node: FipsWorkerNode;
    localStore: Store;
    /** Inbound only. HTL 0 permits local content only; do not forward upstream. */
    serveBlob?: (hash: Hash, peerId: string, signal: AbortSignal, htl: number) => Promise<Uint8Array | null>;
    requestTimeoutMs?: number;
    getUploadLimitBytesPerSecond?: () => number | null;
    peerResourcePolicy?: boolean | PeerResourcePolicy;
    peerResourceBudget?: PeerResourceBudget;
    isPayingPeer?: PayingPeerChecker;
    /** Authenticated capability routes or explicitly configured Hashtree peers. */
    providerRoutes?: FipsBlobRouteSource;
    /** Authenticated adjacent identities to probe before admitting as blob providers. */
    candidatePeerIds?: () => readonly string[];
    /** HTL assigned to discovered candidate peers; defaults to 0 (local-only). */
    discoveredHtl?: number;
    /** Authorize an authenticated FIPS identity before serving local blobs. */
    allowIncomingPeer?: (peerId: string) => boolean | Promise<boolean>;
    /** Skip localStore.get() on outgoing fetches when the caller already checked local cache. */
    skipLocalLookup?: boolean;
    /** Skip localStore.put() on outgoing fetches when the caller owns local cache persistence. */
    skipLocalCacheWrite?: boolean;
}
/**
 * Bridges a running FIPS node into HashtreeWorkerClient.setP2PProvider().
 * Provider selection uses supplied routes or a successful blob-service probe;
 * ordinary FIPS connections alone never qualify a peer as a file provider.
 */
export declare class FipsWorkerP2PProvider implements HashtreeWorkerP2PProvider {
    private readonly options;
    readonly transport: TcpBlobTransport;
    private closed;
    private readonly probed;
    private discovery;
    private readonly firstAvailableWaiters;
    private readonly discoveredHtl;
    constructor(options: FipsWorkerP2PProviderOptions);
    fetch(hashHex: string, peerId?: string, htl?: number, signal?: AbortSignal): Promise<Uint8Array | null>;
    private fetchHash;
    listPeerIds(): Promise<string[]>;
    invalidatePeer(peerId: string): void;
    close(): void;
    private combineRoutes;
    private routes;
    private notifyFirstAvailable;
    /** Bounded service negotiation; ordinary FIPS peers are never assumed to serve files. */
    discoverProviders(returnOnFirstAvailable?: boolean): Promise<void>;
    private fetchRoutes;
}
export declare function createFipsWorkerP2PProvider(options: FipsWorkerP2PProviderOptions): FipsWorkerP2PProvider;
/** Convert an authenticated FSP local-instance roster into local-only blob routes. */
export declare function blobRoutesFromCapabilityRoster(advertisements: readonly FipsCapabilityAdvertisement[]): FipsBlobRoute[];
//# sourceMappingURL=workerProvider.d.ts.map