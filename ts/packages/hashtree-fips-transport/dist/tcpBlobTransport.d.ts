import { PeerResourceBudget, type PayingPeerChecker, type PeerResourcePolicy } from './peerResourceBudget.js';
import { type FipsDatagramEndpoint } from '@fips/tcp';
import { type Hash, type Store } from '@hashtree/core';
import { decodeTcpBlobRequest, decodeTcpBlobResponseHeader, encodeTcpBlobRequest, encodeTcpBlobResponseHeader, TCP_BLOB_DEFAULT_HTL, TCP_BLOB_MAGIC, TCP_BLOB_MAX_BYTES, TCP_BLOB_MAX_HTL, TCP_BLOB_SERVICE_PORT, TCP_BLOB_VERSION, type TcpBlobResponseHeader } from './tcpBlobWire.js';
export { decodeTcpBlobRequest, decodeTcpBlobResponseHeader, encodeTcpBlobRequest, encodeTcpBlobResponseHeader, TCP_BLOB_DEFAULT_HTL, TCP_BLOB_MAGIC, TCP_BLOB_MAX_BYTES, TCP_BLOB_MAX_HTL, TCP_BLOB_SERVICE_PORT, TCP_BLOB_VERSION, type TcpBlobResponseHeader, };
export declare class PeerBlobHashMismatch extends Error {
    constructor();
}
export interface TcpBlobTransportOptions {
    endpoint: FipsDatagramEndpoint;
    localStore: Store;
    /** Optional inbound-only loader after authenticating and admitting the requesting peer. */
    /** Inbound only. HTL 0 permits local content only; do not forward upstream. */
    serveBlob?: (hash: Hash, peerId: string, signal: AbortSignal, htl: number) => Promise<Uint8Array | null>;
    timeoutMs?: number;
    /** Global inbound response bandwidth; null or zero leaves uploads unlimited. */
    getUploadLimitBytesPerSecond?: () => number | null;
    /** Tiered per-peer background limits (baseline vs mutually helpful vs paying peers). */
    peerResourcePolicy?: boolean | PeerResourcePolicy;
    /** Shared PeerResourceBudget instance (overrides peerResourcePolicy if supplied). */
    peerResourceBudget?: PeerResourceBudget;
    /** Identify paying/credited peers eligible for elevated upload/concurrency/forwarding budgets. */
    isPayingPeer?: PayingPeerChecker;
    /** Authorize the authenticated FIPS identity before serving a blob request. */
    allowIncomingPeer?: (peerId: string) => boolean | Promise<boolean>;
    /** Skip localStore.get() on outgoing get() when the caller already checked local cache. */
    skipLocalLookup?: boolean;
    /** Skip localStore.put() on outgoing get() when the caller owns local cache persistence. */
    skipLocalCacheWrite?: boolean;
}
/** Hash-verified Hashtree blobs carried by one reliable TCP/FIPS stream per request. */
export declare class TcpBlobTransport {
    private readonly options;
    private readonly tcp;
    private readonly timeoutMs;
    private fallbackTimer?;
    private acceptScheduled;
    private accepting;
    private polling;
    private readonly peerActivitySeq;
    private readonly waitersByPeer;
    private readonly scheduledWakePeers;
    private activeWaiterCount;
    private activeServingCount;
    private readonly lifetime;
    private readonly outgoing;
    private closing?;
    private get closed();
    private readonly serving;
    private readonly corruptPeers;
    private readonly uploadRateLimiter;
    readonly peerResourceBudget: PeerResourceBudget;
    private readonly v2Pool;
    constructor(options: TcpBlobTransportOptions);
    get(hash: Hash, peerIds: readonly string[], htl?: number, signal?: AbortSignal): Promise<Uint8Array | null>;
    invalidatePeer(peerId: string): void;
    close(): Promise<void>;
    private selectPeers;
    private recordCorruptPeer;
    private whileOpen;
    /** A valid authenticated response proves the peer implements the blob service. */
    probe(peerId: string): Promise<boolean>;
    private createMuxHost;
    private fetchFromPeer;
    private fetchFromPeerV1;
    private onPeerActivity;
    private wakePeerWaiters;
    private wakeWaiters;
    private hasActiveWork;
    private ensureFallbackTimer;
    private scheduleAccept;
    private drainAccept;
    private pollTick;
    private serve;
    private verifiedGet;
    private waitForPeerActivity;
    private waitEstablished;
    private reserveUploadChunk;
    private writeAll;
    private readExact;
}
//# sourceMappingURL=tcpBlobTransport.d.ts.map