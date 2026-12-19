import { FipsNostrPubsubClient, FipsNostrPubsubEventSource, openPublicPeerFeedSource, publicPeerSource, type FipsNostrPubsubClientOptions, type RuntimeSource } from 'nostr-pubsub';
import { fromHex, toHex, type Hash, type Store } from '@hashtree/core';
import {
  FipsNode,
  identityFromSecretKey,
  type FipsIdentity,
  type Logger,
  type PeerEvent,
} from '@fips/core';
import { WebRtcTransport, type WebRtcTransportConfig } from '@fips/transport-webrtc';
import { openBrowserAnnouncements } from './browserAnnouncements.js';
import { WebSocketTransport } from '@fips/transport-websocket';
import {
  DEFAULT_FIPS_DISCOVERY_APP,
  DEFAULT_FIPS_WEBSOCKET_SEED_URLS,
} from './constants.js';
import { DEFAULT_P2P_BLOB_HTL, P2PBlobRouter } from './p2pBlobRouter.js';
import {
  PeerResourceBudget,
  type PayingPeerChecker,
  type PeerResourcePolicy,
} from './peerResourceBudget.js';
import {
  createFipsWorkerP2PProvider,
  type FipsBlobRouteSource,
  type HashtreeWorkerP2PProvider,
} from './workerProvider.js';

export { openBrowserAnnouncements } from './browserAnnouncements.js';

const ROOT_HINT_KINDS = [30064, 30078];
const DEFAULT_NOSTR_MAX_HOPS = 6;

const DEFAULT_STUN_SERVERS = [
  'stun:stun.l.google.com:19302',
  'stun:stun.cloudflare.com:3478',
];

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

export type BrowserHashtreeFipsProviderOptions = BrowserHashtreeFipsProviderBaseOptions & (
  | { identity: FipsIdentity; deviceSecretKey?: never }
  | { identity?: never; deviceSecretKey: Uint8Array | string }
);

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

export function supportsBrowserHashtreeFips(): boolean {
  return typeof WebSocket !== 'undefined' && typeof RTCPeerConnection !== 'undefined';
}

/**
 * Starts a browser FIPS node whose links and routes are discovered over Nostr,
 * then exposes Hashtree's worker-provider surface over authenticated FIPS data.
 */
export async function createBrowserHashtreeFipsProvider(
  options: BrowserHashtreeFipsProviderOptions,
): Promise<BrowserHashtreeFipsProvider> {
  return createBrowserProvider(options, resolveBrowserTransports(options));
}

function resolveBrowserTransports(options: BrowserHashtreeFipsProviderOptions, hasDiscovery = !!options.discoveryProvider) {
  if (!supportsBrowserHashtreeFips()) {
    throw new Error('browser FIPS requires WebSocket and RTCPeerConnection');
  }
  const relays = normalizeRelayUrls(options.relays);
  if (relays.length === 0 && !hasDiscovery) {
    throw new Error('browser FIPS requires at least one Nostr relay');
  }
  const requestedSeeds = options.websocketSeedUrls ?? DEFAULT_FIPS_WEBSOCKET_SEED_URLS;
  const websocketSeedUrls = normalizeWebSocketSeedUrls(requestedSeeds);
  if (requestedSeeds.length && !websocketSeedUrls.length) {
    throw new Error('browser FIPS requires at least one WebSocket bootstrap seed');
  }
  const webSocketTransport = websocketSeedUrls.length ? new WebSocketTransport({
    seedUrls: websocketSeedUrls,
    logger: options.logger,
  }) : undefined;
  return { relays, webSocketTransport };
}

async function createBrowserProvider(
  options: BrowserHashtreeFipsProviderOptions,
  { relays, webSocketTransport }: ReturnType<typeof resolveBrowserTransports>,
): Promise<BrowserHashtreeFipsProvider> {
  const identity = options.identity ?? await identityFromSecretKey(readSecretKey(options.deviceSecretKey));
  const webRtcTransport = new WebRtcTransport({
    relays,
    discoveryProvider: options.discoveryProvider,
    stunServers: [...(options.stunServers ?? DEFAULT_STUN_SERVERS)],
    advertiseOnNostr: true,
    acceptConnections: true,
    autoConnect: true,
    discoveryApp: options.discoveryApp ?? DEFAULT_FIPS_DISCOVERY_APP,
    maxConnections: options.maxConnections ?? 8,
    connectTimeoutMs: options.connectTimeoutMs ?? 30_000,
    relayConnectTimeoutMs: options.relayConnectTimeoutMs ?? 8_000,
    iceGatherTimeoutMs: options.iceGatherTimeoutMs ?? 2_500,
    allowIncomingPeer: options.allowIncomingPeer,
    logger: options.logger,
  });
  const peerResourceBudget = options.peerResourceBudget ?? new PeerResourceBudget({
    policy: options.peerResourcePolicy ?? {
      sharing: { paused: () => {
        const network = (globalThis.navigator as Navigator & {
          connection?: { saveData?: boolean; type?: string };
        } | undefined)?.connection;
        return network?.saveData === true || network?.type === 'cellular';
      } },
    },
    defaultEnabled: true,
    isPayingPeer: options.isPayingPeer,
  });
  if (options.peerResourceBudget && options.isPayingPeer) {
    peerResourceBudget.setPayingPeerChecker(options.isPayingPeer);
  }
  const node = new FipsNode({
    identity,
    transports: webSocketTransport ? [webSocketTransport, webRtcTransport] : [webRtcTransport],
    forwarding: options.forwarding ?? true,
    sharing: peerResourceBudget.enabled ? peerResourceBudget.sharing : undefined,
    routingMode: 'reply_learned',
    logger: options.logger,
  });
  const paths = new Map<string, { peerId: string; address: string }>();
  function listConnectedPeerIds(): string[] {
    const peers = new Map<string, string>();
    for (const { peerId, address } of paths.values()) {
      if (!peers.has(peerId)) peers.set(peerId, address);
    }
    return [...peers.values()];
  }
  const router = new P2PBlobRouter({
    localStore: options.localStore,
    readLocalBlob: options.readLocalBlob,
    getConnectedPeerIds: () => provider.listPeerIds(),
    fetchFromPeer: (hashHex, peerId, htl, signal) => provider.fetch(hashHex, peerId, htl, signal),
    skipLocalCacheWrite: options.skipLocalCacheWrite,
    peerResourceBudget,
  });
  const useBuiltinRouter = options.serveBlob === undefined;
  const provider = createFipsWorkerP2PProvider({
    node,
    localStore: useBuiltinRouter ? router.cachedStore : options.localStore,
    serveBlob: options.serveBlob ?? ((hash, peerId, signal, htl) => router.serveBlob(hash, peerId, signal, htl)),
    getUploadLimitBytesPerSecond: options.getUploadLimitBytesPerSecond,
    peerResourceBudget,
    requestTimeoutMs: options.requestTimeoutMs,
    providerRoutes: options.providerRoutes,
    discoveredHtl: options.discoveredHtl ?? (useBuiltinRouter ? DEFAULT_P2P_BLOB_HTL : 0),
    allowIncomingPeer: options.allowIncomingPeer,
    candidatePeerIds: listConnectedPeerIds,
    skipLocalLookup: options.skipLocalLookup,
    skipLocalCacheWrite: options.skipLocalCacheWrite,
  });
  const removePeerListener = node.on('peer', (data) => {
    const event = data as PeerEvent & { peerId?: string };
    const peerId = event.peerId ?? event.remotePubkey.slice(2).toLowerCase();
    const path = `${event.remoteAddr.transport}:${event.remoteAddr.addr}`;
    if (event.state === 'connected') {
      const hadPath = paths.get(path)?.peerId === peerId;
      paths.set(path, { peerId, address: event.remotePubkey });
      if (!hadPath) {
        // A reconnecting or restarted peer has fresh TCP state; discard any
        // cached v2 mux sessions or negative probe entries before re-probing.
        provider.invalidatePeer?.(event.remotePubkey);
      }
    } else if (paths.get(path)?.peerId === peerId) {
      paths.delete(path);
      provider.invalidatePeer?.(event.remotePubkey);
    }
    void provider.discoverProviders();
  });

  let stopped = false;
  const stop = async (): Promise<void> => {
    if (stopped) return;
    stopped = true;
    removePeerListener();
    paths.clear();
    router.close();
    provider.close();
    await node.stop();
  };
  try {
    await node.start();
  } catch (error) {
    await stop().catch(() => undefined);
    throw error;
  }
  return {
    fetch: (hashHex, peerId, htl, signal) => (
      useBuiltinRouter
        ? router.fetch(hashHex, peerId, htl, signal)
        : provider.fetch(hashHex, peerId, htl, signal)
    ),
    listPeerIds: () => provider.listPeerIds(),
    aggregateRouting: useBuiltinRouter,
    node,
    localPeerId: toHex(identity.publicKey),
    router,
    peerResourceBudget,
    observePeerHint: (peerId) => router.observePeerHint(peerId),
    listConnectedPeerIds,
    webRtcTransport,
    webSocketTransport,
    stop,
  };
}

function readSecretKey(secret: Uint8Array | string): Uint8Array {
  const bytes = typeof secret === 'string' ? fromHex(secret) : new Uint8Array(secret);
  if (bytes.byteLength !== 32) {
    throw new Error(`FIPS device secret must be 32 bytes, got ${bytes.byteLength}`);
  }
  return bytes;
}

function normalizeRelayUrls(relays: readonly string[]): string[] {
  const normalized = new Set<string>();
  for (const relay of relays) {
    const value = relay.trim().replace(/\/+$/, '');
    if (value) {
      const url = new URL(value);
      if (url.protocol !== 'ws:' && url.protocol !== 'wss:') throw new Error('Nostr relay URL must use ws: or wss:');
      normalized.add(value);
    }
  }
  return [...normalized];
}

function normalizeWebSocketSeedUrls(seedUrls: readonly string[]): string[] {
  const normalized = new Set<string>();
  for (const seedUrl of seedUrls) {
    const value = seedUrl.trim().replace(/\/+$/, '');
    if (value) normalized.add(value);
  }
  return [...normalized];
}

export type BrowserHashtreeNostrProviderOptions = BrowserHashtreeFipsProviderOptions & { discoveryProvider?: never } & Pick<
  FipsNostrPubsubClientOptions, 'allowedKinds' | 'limits' | 'retainedEventReader'
> & {
  onNostrError?: FipsNostrPubsubClientOptions['onError'];
  /** Restrict event interests and retained history to application-admitted identities. */
  nostrPeers?: () => readonly string[];
};

export interface BrowserHashtreeNostrProvider extends BrowserHashtreeFipsProvider {
  readonly nostrSource: RuntimeSource;
  refreshNostrPeers(): void;
}

/** Files and events share one authenticated FIPS node, identity and set of links. */
export async function createBrowserHashtreeNostrProvider(
  options: BrowserHashtreeNostrProviderOptions,
): Promise<BrowserHashtreeNostrProvider> {
  // Validate before opening durable announcements, even when only local/FIPS
  // carriers are chosen. This provider supplies its own retained discovery.
  const transports = resolveBrowserTransports(options, true);
  const identity = options.identity ?? await identityFromSecretKey(readSecretKey(options.deviceSecretKey));
  const announcements = await openBrowserAnnouncements(toHex(identity.publicKey),
    options.discoveryApp ?? DEFAULT_FIPS_DISCOVERY_APP, options.relays, options.retainedEventReader,
    error => options.onNostrError?.(error, { operation: 'receive' }));
  let provider: BrowserHashtreeFipsProvider;
  try {
    provider = await createBrowserProvider({ ...options, identity, deviceSecretKey: undefined,
      discoveryProvider: announcements.discovery }, transports);
  } catch (error) { await announcements.close(); throw error; }
  let client: FipsNostrPubsubClient;
  try {
    client = new FipsNostrPubsubClient({
      node: provider.node,
      localPeerId: provider.localPeerId,
      peers: options.nostrPeers ?? (() => provider.listConnectedPeerIds()),
      retainedEventReader: announcements.retained,
      allowedKinds: options.allowedKinds ? [...new Set([...options.allowedKinds, 37195])] : undefined,
      limits: { maxFiltersPerSubscription: 32, maxHops: DEFAULT_NOSTR_MAX_HOPS, ...options.limits },
      onError: options.onNostrError,
    }).start();
  } catch (error) {
    try { await provider.stop(); } finally { await announcements.close(); }
    throw error;
  }
  const transport = new FipsNostrPubsubEventSource(client);
  // Discovery owns its fixed app namespace on the underlying transport.
  announcements.attach(transport);
  let feed: Awaited<ReturnType<typeof openPublicPeerFeedSource>> | undefined;
  try {
    feed = await openDefaultPublicPeerFeed(transport, options.allowedKinds);
  } catch (error) {
    try { await announcements.close(); } finally {
      try { await client.stop(); } finally { await provider.stop(); }
    }
    throw error;
  }
  const nostrSource = feed ?? publicPeerSource(transport);
  const hintSubscription = await nostrSource.subscribe?.([{ kinds: ROOT_HINT_KINDS }], (record) => {
    if (record.source.kind === 'fips-endpoint' && record.source.id) {
      provider.observePeerHint(record.source.id);
    }
  });
  let stopped = false;
  return {
    ...provider,
    nostrSource,
    refreshNostrPeers: () => client.refreshPeers(),
    stop: async () => {
      if (stopped) return;
      stopped = true;
      hintSubscription?.close();
      feed?.close();
      try { await announcements.close(); } finally {
        try { await client.stop(); } finally { await provider.stop(); }
      }
    },
  };
}

async function openDefaultPublicPeerFeed(
  transport: FipsNostrPubsubEventSource,
  allowedKinds?: readonly number[],
): Promise<Awaited<ReturnType<typeof openPublicPeerFeedSource>> | undefined> {
  if (allowedKinds) {
    const publicKinds = [...new Set(allowedKinds.filter(isPublicFeedKind))];
    return publicKinds.length > 0
      ? openPublicPeerFeedSource(transport, { type: 'latest', kinds: publicKinds })
      : undefined;
  }
  return openPublicPeerFeedSource(transport, { type: 'public' });
}

function isPublicFeedKind(kind: number): boolean {
  return Number.isSafeInteger(kind)
    && kind >= 0
    && kind <= 65_535
    && kind !== 4
    && kind !== 13
    && kind !== 14
    && kind !== 1059
    && kind !== 1060
    && (kind < 20_000 || kind >= 30_000);
}
