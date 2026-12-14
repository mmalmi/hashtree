import { type FipsNostrPubsubClientOptions, type RuntimeSource } from 'nostr-pubsub';
import { type Hash, type Store } from '@hashtree/core';
import { FipsNode, type FipsIdentity, type Logger } from '@fips/core';
import { WebRtcTransport, type WebRtcTransportConfig } from '@fips/transport-webrtc';
import { WebSocketTransport } from '@fips/transport-websocket';
import { P2PBlobRouter } from './p2pBlobRouter.js';
import { PeerResourceBudget, type PayingPeerChecker, type PeerResourcePolicy } from './peerResourceBudget.js';
import { type FipsBlobRouteSource, type HashtreeWorkerP2PProvider } from './workerProvider.js';
export { openBrowserAnnouncements } from './browserAnnouncements.js';
interface BrowserHashtreeFipsProviderBaseOptions {
    relays: readonly string[];
    /** Application-owned discovery routing, including durable local announcements. */
    discoveryProvider?: WebRtcTransportConfig['discoveryProvider'];
    localStore: Store;
    /** Optional inbound-only local blob reader used inside P2PBlobRouter before bounded forwarding. */
    readLocalBlob?: (hash: Hash, peerId: string, signal: AbortSignal) => Promise<Uint8Array | null>;
    /** Serve authorized incoming requests without changing outgoing local-cache reads. */
    /** Inbound only. HTL 0 permits local content only; do not forward upstream. */
    serveBlob?: (hash: Hash, peerId: string, signal: AbortSignal, htl: number) => Promise<Uint8Array | null>;
    discoveryApp?: string;
    stunServers?: readonly string[];
    /** Authenticated first-adjacency seeds. [] disables WebSocket bootstrap; omission uses the public defaults. */
    websocketSeedUrls?: readonly string[];
    maxConnections?: number;
    connectTimeoutMs?: number;
    relayConnectTimeoutMs?: number;
    iceGatherTimeoutMs?: number;
    requestTimeoutMs?: number;
    getUploadLimitBytesPerSecond?: () => number | null;
    /** Tiered per-peer background limits (enabled by default in browsers; pass false to disable). */
    peerResourcePolicy?: boolean | PeerResourcePolicy;
    /** Shared PeerResourceBudget instance (overrides peerResourcePolicy if supplied). */
    peerResourceBudget?: PeerResourceBudget;
    /** Identify paying/credited peers eligible for elevated upload/concurrency/forwarding budgets. */
    isPayingPeer?: PayingPeerChecker;
    /** Authenticated capability routes or explicitly configured remote Hashtree peers. */
    providerRoutes?: FipsBlobRouteSource;
    /** HTL assigned to discovered WebRTC peers; defaults to 4 when using the built-in blob router. */
    discoveredHtl?: number;
    /** Reject unsolicited WebRTC offers before creating a peer connection or FIPS link. */
    allowIncomingPeer?: WebRtcTransportConfig['allowIncomingPeer'];
    forwarding?: boolean;
    logger?: Logger;
    /** Skip localStore.get() on outgoing fetches when the worker already checked IDB. */
    skipLocalLookup?: boolean;
    /** Skip localStore.put() on outgoing fetches when the worker already persists verified blobs. */
    skipLocalCacheWrite?: boolean;
}
export type BrowserHashtreeFipsProviderOptions = BrowserHashtreeFipsProviderBaseOptions & ({
    identity: FipsIdentity;
    deviceSecretKey?: never;
} | {
    identity?: never;
    deviceSecretKey: Uint8Array | string;
});
export interface BrowserHashtreeFipsProvider extends HashtreeWorkerP2PProvider {
    /** True when `fetch(hash, undefined, htl, signal)` owns adaptive hint-first P2PBlobRouter routing. */
    readonly aggregateRouting: boolean;
    readonly node: FipsNode;
    readonly localPeerId: string;
    readonly router: P2PBlobRouter;
    readonly peerResourceBudget: PeerResourceBudget;
    observePeerHint(peerId: string | undefined): void;
    listConnectedPeerIds(): string[];
    readonly webRtcTransport: WebRtcTransport;
    readonly webSocketTransport?: WebSocketTransport;
    stop(): Promise<void>;
}
export declare function supportsBrowserHashtreeFips(): boolean;
/**
 * Starts a browser FIPS node whose links and routes are discovered over Nostr,
 * then exposes Hashtree's worker-provider surface over authenticated FIPS data.
 */
export declare function createBrowserHashtreeFipsProvider(options: BrowserHashtreeFipsProviderOptions): Promise<BrowserHashtreeFipsProvider>;
export type BrowserHashtreeNostrProviderOptions = BrowserHashtreeFipsProviderOptions & {
    discoveryProvider?: never;
} & Pick<FipsNostrPubsubClientOptions, 'allowedKinds' | 'limits' | 'retainedEventReader'> & {
    onNostrError?: FipsNostrPubsubClientOptions['onError'];
    /** Restrict event interests and retained history to application-admitted identities. */
    nostrPeers?: () => readonly string[];
};
export interface BrowserHashtreeNostrProvider extends BrowserHashtreeFipsProvider {
    readonly nostrSource: RuntimeSource;
    refreshNostrPeers(): void;
}
/** Files and events share one authenticated FIPS node, identity and set of links. */
export declare function createBrowserHashtreeNostrProvider(options: BrowserHashtreeNostrProviderOptions): Promise<BrowserHashtreeNostrProvider>;
//# sourceMappingURL=browserProvider.d.ts.map