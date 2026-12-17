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
    private p2pAggregateRoutingAtInit;
    private initPromise;
    private initPending;
    private pendingRequests;
    private eventListeners;
    private sourceBridges;
    private sourceRevisions;
    private defaultNostrSourceId;
    private treeRootListeners;
    private blossomBandwidthListeners;
    private ownBlossomServersListeners;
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
    /** Attach or detach the default external Nostr source (e.g. FIPS pubsub). */
    setNostrSource(source: RuntimeSource | null): Promise<void>;
    /** Attach or detach a named external Nostr source alongside other attached sources (e.g. `fips`, `hashtree-index`). */
    setNamedNostrSource(sourceId: string, source: RuntimeSource | null): Promise<void>;
    setP2PProvider(provider: WorkerP2PProvider | null): void;
    private notifyP2PProviderState;
    setBlossomServers(servers: BlossomServerConfig[], options?: {
        discoverOwnServers?: boolean;
    }): Promise<void>;
    setStorageMaxBytes(maxBytes: number): Promise<void>;
    /** Relay changes revoke fixed HTTP bootstrap unless explicitly allowed again. */
    setRelays(relays: string[], policy?: {
        graphBootstrap?: boolean;
    }): Promise<void>;
    subscribeTreeRoots(pubkey: string): Promise<void>;
    unsubscribeTreeRoots(pubkey: string): Promise<void>;
    onTreeRootUpdate(listener: (update: TreeRootUpdate) => void): () => void;
    onBlossomBandwidth(listener: (stats: BlossomBandwidthStats) => void): () => void;
    onOwnBlossomServers(listener: (servers: string[]) => void): () => void;
    close(): Promise<void>;
}
//# sourceMappingURL=relay-client.d.ts.map