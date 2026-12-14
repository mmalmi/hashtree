import { type ConnectionId, type FipsTcpEndpoint } from '@fips/tcp';
import { type Hash } from '@hashtree/core';
import type { InboundPeerPermit } from './peerResourceBudget.js';
export declare const TCP_BLOB_V2_VERSION = 2;
export declare const V2_MAX_CHUNK_BYTES: number;
export declare class V2UnsupportedError extends Error {
    constructor();
}
export interface TcpBlobIoHost {
    readonly tcp: FipsTcpEndpoint;
    readonly lifetime: AbortSignal;
    readonly maxBytes: number;
    readonly defaultTimeoutMs: number;
    readonly hashMismatchError: () => Error;
    getPeerActivitySeq(peerKey: string): number;
    waitForPeerActivity(peerKey: string, sinceSeq: number, maxMs: number, signal?: AbortSignal, idle?: boolean): Promise<void>;
    ensureFallbackTimer(): void;
    trackOutgoing(connection: ConnectionId): void;
    untrackOutgoing(connection: ConnectionId): void;
    setServingActive(delta: 1 | -1): void;
    writeAll(connection: ConnectionId, data: Uint8Array, deadline: number, response?: boolean, signal?: AbortSignal, peerKey?: string, idleTimeoutMs?: number): Promise<void>;
    readExact(connection: ConnectionId, size: number, deadline: number, signal?: AbortSignal, peerKey?: string, idleTimeoutMs?: number): Promise<Uint8Array>;
    serveBlob(hash: Hash, peerId: string, signal: AbortSignal, htl: number): Promise<Uint8Array | null>;
    acquireInboundPeer?(peerId: string, signal?: AbortSignal): Promise<InboundPeerPermit | null>;
    noteForwardingClamped?(): void;
    recordVerifiedDownload?(peerKey: string, bytes: number): void;
    cacheFetchedBlob(hash: Hash, data: Uint8Array, signal?: AbortSignal): Promise<void>;
    normalizePeerKey(peer: string): string;
}
export declare function encodeV2Get(reqId: number, hash: Uint8Array, htl: number): Uint8Array;
export declare function encodeV2Cancel(reqId: number): Uint8Array;
export declare class TcpBlobV2ClientPool {
    private readonly host;
    private readonly sessionsByPeer;
    private readonly v1OnlyUntil;
    constructor(host: TcpBlobIoHost);
    isV1Only(peerKey: string): boolean;
    markV1Only(peerKey: string, ttlMs?: number): void;
    clearV1Only(peerKey: string): void;
    closePeerSessions(peer: string, reason?: Error): void;
    fetch(peer: string, hash: Hash, idleTimeoutMs: number, htl: number, signal?: AbortSignal): Promise<Uint8Array | null>;
    close(): void;
    private pickSession;
}
/** Serve a persistent multiplexed v2 connection with fair 32 KiB chunk interleaving. */
export declare function serveV2Connection(host: TcpBlobIoHost, connection: ConnectionId, peerId: string, peerKey: string, sessionController: AbortController): Promise<void>;
//# sourceMappingURL=tcpBlobMux.d.ts.map