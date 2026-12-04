import type { NostrFilter, RuntimeSource, RuntimeSubscription, RuntimeSubscriptionHandlers, RuntimeQueryOptions, RuntimeQueryResult, RuntimePublishResult } from 'nostr-pubsub';
import type { WorkerFactory, WorkerP2PProvider } from './client.js';
import type { BlossomBandwidthStats, BlossomServerConfig, PeerStats as RelayPeerStats, RelayStats, SignedEvent as RelayWorkerSignedEvent, TreeRootInfo, WorkerConfig as RelayWorkerConfig, WorkerRequest as RelayWorkerRequest, WorkerResponse as RelayWorkerResponse } from './relay/protocol.js';
export interface TreeRootUpdate extends TreeRootInfo {
    npub: string;
    treeName: string;
}
export type RelayWorkerClientConfig = RelayWorkerConfig;
export type { BlossomBandwidthStats, BlossomServerConfig, RelayPeerStats, RelayStats, TreeRootInfo, RelayWorkerConfig, RelayWorkerRequest, RelayWorkerResponse, };
export declare class RelayWorkerClient {
    private readonly workerFactory;
    private readonly config;
    private worker;
    private workerReady;
    private p2pProvider;
    private activeP2PFetches;
    private p2pProviderEnabledAtInit;
    private p2pPeerListSupportedAtInit;
    private initPromise;
    private initPending;
    private pendingRequests;
    private eventListeners;
    private sourceBridge;
    private sourceRevision;
    private treeRootListeners;
    private blossomBandwidthListeners;
    constructor(workerFactory: WorkerFactory, config: RelayWorkerClientConfig);
    init(): Promise<void>;
    private spawnWorker;
    private handleP2PFetch;
    private cancelP2PFetch;
    private cancelAllP2PFetches;
    private handleP2PPeerList;
    private getNostrExtension;
    private handleSignRequest;
    private handleEncryptRequest;
    private handleDecryptRequest;
    private nextRequestId;
    private resolvePending;
    private rejectPending;
    private rejectAllPending;
    private request;
    registerMediaPort(port: MessagePort, debug?: boolean): Promise<void>;
    getTreeRootInfo(npub: string, treeName: string): Promise<TreeRootInfo | null>;
    getPeerStats(): Promise<RelayPeerStats[]>;
    getRelayStats(): Promise<RelayStats[]>;
    setIdentity(pubkey: string, nsecHex?: string): Promise<void>;
    subscribeEvents(filters: NostrFilter[], handlers: RuntimeSubscriptionHandlers): RuntimeSubscription;
    queryEvents(filters: NostrFilter[], options?: RuntimeQueryOptions): Promise<RuntimeQueryResult>;
    publishEvent(event: RelayWorkerSignedEvent): Promise<RuntimePublishResult>;
    /** Seed the retained event cache without publishing or signing anything. */
    ingestEvents(events: RelayWorkerSignedEvent[]): Promise<void>;
    /** Attach pubsub on the same FIPS node already used by the blob provider. */
    setNostrSource(source: RuntimeSource | null): Promise<void>;
    setP2PProvider(provider: WorkerP2PProvider | null): void;
    private notifyP2PProviderState;
    setBlossomServers(servers: BlossomServerConfig[]): Promise<void>;
    setStorageMaxBytes(maxBytes: number): Promise<void>;
    /** Relay changes revoke fixed HTTP bootstrap unless explicitly allowed again. */
    setRelays(relays: string[], policy?: {
        graphBootstrap?: boolean;
    }): Promise<void>;
    subscribeTreeRoots(pubkey: string): Promise<void>;
    unsubscribeTreeRoots(pubkey: string): Promise<void>;
    onTreeRootUpdate(listener: (update: TreeRootUpdate) => void): () => void;
    onBlossomBandwidth(listener: (stats: BlossomBandwidthStats) => void): () => void;
    close(): Promise<void>;
}
//# sourceMappingURL=relay-client.d.ts.map