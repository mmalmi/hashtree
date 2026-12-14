import { type CID } from '@hashtree/core';
import type { BlossomBandwidthState, BlossomServerConfig, BlobSource, ConnectivityState, RawBlockInput, RootResolveOptions, StoredBlockResult, WorkerDiagnosticEvent, UploadProgressState, WorkerConfig } from './protocol.js';
export type WorkerFactory = URL | string | (new () => Worker);
export type P2PFetchHandler = (hashHex: string, peerId?: string, htl?: number, signal?: AbortSignal) => Promise<Uint8Array | null>;
export type P2PPeerListHandler = () => string[] | Promise<string[]>;
export interface WorkerP2PProvider {
    fetch: P2PFetchHandler;
    /** Omit when fetch owns discovery and accepts an undefined peer ID. */
    listPeerIds?: P2PPeerListHandler;
    /** True when `fetch(hash, undefined, htl, signal)` owns adaptive routing (e.g. P2PBlobRouter) while keeping `listPeerIds` for stats. */
    aggregateRouting?: boolean;
}
export declare class HashtreeWorkerClient {
    private readonly workerFactory;
    private readonly config;
    private worker;
    private workerReady;
    private initPromise;
    private pending;
    private connectivityListeners;
    private uploadProgressListeners;
    private blossomBandwidthListeners;
    private diagnosticListeners;
    private extensionListeners;
    private extensionErrorListeners;
    private rootWatchListeners;
    private pendingRootWatchUpdates;
    private p2pFetchHandler;
    private p2pPeerListHandler;
    private p2pAggregateRouting;
    private activeP2PFetches;
    constructor(workerFactory: WorkerFactory, config?: WorkerConfig);
    init(): Promise<void>;
    private spawnWorker;
    private handleWorkerFailure;
    private notifyExtensionError;
    private rejectAllPending;
    private resolvePending;
    private rejectPending;
    private handleP2PFetch;
    private cancelP2PFetch;
    private cancelAllP2PFetches;
    private handleP2PPeerList;
    private request;
    private initIfNeeded;
    putBlob(data: Uint8Array, mimeType?: string, upload?: boolean): Promise<{
        hashHex: string;
        nhash: string;
    }>;
    /** Store an encrypted, peer-shareable file locally; uploading is opt-in. */
    putFile(data: Uint8Array, options?: {
        upload?: boolean;
    }): Promise<{
        hashHex: string;
        nhash: string;
    }>;
    /** Store raw bytes; peerShare explicitly permits peers to read those unchanged bytes. */
    putBlock(data: Uint8Array, options?: {
        hashHex?: string;
        mimeType?: string;
        upload?: boolean;
        peerShare?: boolean;
    }): Promise<StoredBlockResult>;
    /** Store raw blocks; peerShare authorizes only this batch after every hash validates. */
    putBlocks(blocks: RawBlockInput[], options?: {
        upload?: boolean;
        peerShare?: boolean;
    }): Promise<StoredBlockResult[]>;
    beginPutBlobStream(mimeType?: string, upload?: boolean): Promise<string>;
    appendPutBlobStream(streamId: string, chunk: Uint8Array): Promise<void>;
    finishPutBlobStream(streamId: string): Promise<{
        hashHex: string;
        nhash: string;
    }>;
    cancelPutBlobStream(streamId: string): Promise<void>;
    getBlob(hashHex: string, options?: {
        sourceIds?: readonly string[];
        skipPrimary?: boolean;
        htl?: number;
    }): Promise<{
        data: Uint8Array;
        source: BlobSource;
    }>;
    hasBlob(hashHex: string, options?: {
        sourceIds?: readonly string[];
        skipPrimary?: boolean;
    }): Promise<{
        available: boolean;
        size?: number;
        source?: BlobSource;
    }>;
    getBlobForPeer(hashHex: string, options?: {
        sourceIds?: readonly string[];
    }): Promise<Uint8Array | null>;
    setBlossomServers(servers: BlossomServerConfig[]): Promise<void>;
    registerMediaPort(port: MessagePort): Promise<void>;
    setStorageMaxBytes(maxBytes: number): Promise<void>;
    getStorageStats(): Promise<{
        items: number;
        bytes: number;
        maxBytes: number;
    }>;
    probeConnectivity(): Promise<ConnectivityState>;
    resolveRoot(npub: string, path?: string, options?: RootResolveOptions): Promise<CID | null>;
    watchRoot(npub: string, path: string | undefined, listener: (cid: CID | null) => void, options?: RootResolveOptions): Promise<() => Promise<void>>;
    onConnectivityUpdate(listener: (state: ConnectivityState) => void): () => void;
    onUploadProgress(listener: (progress: UploadProgressState) => void): () => void;
    onBlossomBandwidth(listener: (stats: BlossomBandwidthState) => void): () => void;
    onDiagnostic(listener: (event: WorkerDiagnosticEvent) => void): () => void;
    onExtensionMessage(listener: (message: unknown) => void): () => void;
    onExtensionError(listener: (error: Error) => void): () => void;
    postExtensionMessage(message: unknown, transfer?: Transferable[]): Promise<void>;
    setP2PFetchHandler(handler: P2PFetchHandler | null): void;
    setP2PPeerListHandler(handler: P2PPeerListHandler | null): void;
    setP2PProvider(provider: WorkerP2PProvider | null): void;
    private notifyP2PProviderState;
    close(): Promise<void>;
}
//# sourceMappingURL=client.d.ts.map