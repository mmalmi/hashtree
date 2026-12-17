import type { NostrFilter, RuntimeSource, RuntimeSubscription, RuntimeSubscriptionHandlers, RuntimeQueryOptions, RuntimeQueryResult, RuntimePublishResult } from 'nostr-pubsub';
import { serveNostrSource } from './nostrSourcePort.js';
import type { WorkerFactory, WorkerP2PProvider } from './client.js';
import type {
  BlossomBandwidthStats,
  BlossomServerConfig,
  PeerStats as RelayPeerStats,
  RelayStats,
  SignedEvent as RelayWorkerSignedEvent,
  TreeRootInfo,
  UnsignedEvent as RelayWorkerUnsignedEvent,
  WorkerConfig as RelayWorkerConfig,
  WorkerRequest as RelayWorkerRequest,
  WorkerResponse as RelayWorkerResponse,
} from './relay/protocol.js';

const REQUEST_TIMEOUT_MS = 30_000;

type PendingRequest = {
  resolve: (message: RelayWorkerResponse) => void;
  reject: (error: Error) => void;
  timeoutId: ReturnType<typeof setTimeout>;
};

type NostrExtension = {
  signEvent?: (event: RelayWorkerUnsignedEvent) => Promise<RelayWorkerSignedEvent>;
  nip44?: {
    encrypt?: (pubkey: string, plaintext: string) => Promise<string>;
    decrypt?: (pubkey: string, ciphertext: string) => Promise<string>;
  };
};

type RelayWorkerRequestPayload = RelayWorkerRequest extends infer T
  ? T extends { id: string }
    ? Omit<T, 'id'>
    : never
  : never;

type SignEventMessage = Extract<RelayWorkerResponse, { type: 'signEvent' }>;
type EncryptMessage = Extract<RelayWorkerResponse, { type: 'nip44Encrypt' }>;
type DecryptMessage = Extract<RelayWorkerResponse, { type: 'nip44Decrypt' }>;
export interface TreeRootUpdate extends TreeRootInfo {
  npub: string;
  treeName: string;
}

export type RelayWorkerClientConfig = RelayWorkerConfig;

export type {
  BlossomBandwidthStats,
  BlossomServerConfig,
  RelayPeerStats,
  RelayStats,
  TreeRootInfo,
  RelayWorkerConfig,
  RelayWorkerRequest,
  RelayWorkerResponse,
};

export class RelayWorkerClient {
  private readonly workerFactory: WorkerFactory;
  private readonly config: RelayWorkerClientConfig;
  private worker: Worker | null = null;
  private workerReady = false;
  private p2pProvider: WorkerP2PProvider | null = null;
  private activeP2PFetches = new Map<string, AbortController>();
  private p2pProviderEnabledAtInit = false;
  private p2pPeerListSupportedAtInit = false;
  private p2pAggregateRoutingAtInit = false;
  private initPromise: Promise<void> | null = null;
  private initPending:
    | {
        resolve: () => void;
        reject: (error: Error) => void;
        timeoutId: ReturnType<typeof setTimeout>;
      }
    | null = null;
  private pendingRequests = new Map<string, PendingRequest>();
  private eventListeners = new Map<string, RuntimeSubscriptionHandlers>();
  private sourceBridges = new Map<string, { id: string; close(): void }>();
  private sourceRevisions = new Map<string, number>();
  private defaultNostrSourceId: string | null = null;
  private treeRootListeners = new Set<(update: TreeRootUpdate) => void>();
  private blossomBandwidthListeners = new Set<(stats: BlossomBandwidthStats) => void>();
  private ownBlossomServersListeners = new Set<(servers: string[]) => void>();

  constructor(workerFactory: WorkerFactory, config: RelayWorkerClientConfig) {
    this.workerFactory = workerFactory;
    this.config = config;
  }

  async init(): Promise<void> {
    if (this.initPromise) return this.initPromise;

    try {
      this.spawnWorker();
    } catch (err) {
      throw err instanceof Error ? err : new Error(String(err));
    }

    this.p2pProviderEnabledAtInit = this.p2pProvider !== null;
    this.p2pPeerListSupportedAtInit = this.p2pProvider?.listPeerIds !== undefined;
    this.p2pAggregateRoutingAtInit = this.p2pProvider
      ? (this.p2pProvider.aggregateRouting === true || this.p2pProvider.listPeerIds === undefined)
      : false;
    this.initPromise = new Promise<void>((resolve, reject) => {
      if (!this.worker) {
        reject(new Error('Failed to create worker'));
        return;
      }

      const timeoutId = setTimeout(() => {
        this.initPending = null;
        this.initPromise = null;
        reject(new Error('Worker init timed out'));
      }, REQUEST_TIMEOUT_MS);

      this.initPending = {
        resolve,
        reject,
        timeoutId,
      };

      this.worker.postMessage({
        type: 'init',
        id: this.nextRequestId('worker_init'),
        config: this.config,
        p2pProviderEnabled: this.p2pProviderEnabledAtInit,
        p2pPeerListSupported: this.p2pPeerListSupportedAtInit,
        p2pAggregateRouting: this.p2pAggregateRoutingAtInit,
      } as RelayWorkerRequest);
    });

    return this.initPromise;
  }

  private spawnWorker(): void {
    this.workerReady = false;
    if (this.workerFactory instanceof URL) {
      this.worker = new Worker(this.workerFactory, { type: 'module' });
    } else if (typeof this.workerFactory === 'string') {
      this.worker = new Worker(this.workerFactory, { type: 'module' });
    } else {
      this.worker = new this.workerFactory();
    }

    this.worker.onmessage = (event: MessageEvent<RelayWorkerResponse>) => {
      const message = event.data;

      if (message.type === 'ready') {
        this.workerReady = true;
        const aggregateRouting = this.p2pProvider
          ? (this.p2pProvider.aggregateRouting === true || this.p2pProvider.listPeerIds === undefined)
          : false;
        if ((this.p2pProvider !== null) !== this.p2pProviderEnabledAtInit
          || (this.p2pProvider?.listPeerIds !== undefined) !== this.p2pPeerListSupportedAtInit
          || aggregateRouting !== this.p2pAggregateRoutingAtInit) {
          this.notifyP2PProviderState();
        }
        if (this.initPending) {
          clearTimeout(this.initPending.timeoutId);
          this.initPending.resolve();
          this.initPending = null;
        }
        return;
      }

      if (message.type === 'void' && message.error && message.id && this.eventListeners.has(message.id)) {
        this.eventListeners.get(message.id)?.onError?.(new Error(message.error));
        return;
      }
      if (message.type === 'event') {
        this.eventListeners.get(message.subId)?.onEvent(message.event, message.info ?? { source: 'worker', cached: false });
        return;
      }
      if (message.type === 'nostrStatus') {
        this.eventListeners.get(message.subId)?.onEose?.(message.status);
        return;
      }
      if (message.type === 'blossomBandwidth') {
        for (const listener of this.blossomBandwidthListeners) {
          listener(message.stats);
        }
        return;
      }

      if (message.type === 'ownBlossomServers') {
        for (const listener of this.ownBlossomServersListeners) {
          listener(message.servers);
        }
        return;
      }

      if (message.type === 'treeRootUpdate') {
        for (const listener of this.treeRootListeners) {
          const { type, ...update } = message;
          void type;
          listener(update);
        }
        return;
      }

      if (message.type === 'p2pFetch') {
        void this.handleP2PFetch(message.requestId, message.hashHex, message.htl, message.peerId);
        return;
      }

      if (message.type === 'p2pFetchCancel') {
        this.cancelP2PFetch(message.requestId);
        return;
      }

      if (message.type === 'p2pPeerList') {
        void this.handleP2PPeerList(message.requestId);
        return;
      }

      if (message.type === 'signEvent') {
        void this.handleSignRequest(message);
        return;
      }

      if (message.type === 'nip44Encrypt') {
        void this.handleEncryptRequest(message);
        return;
      }

      if (message.type === 'nip44Decrypt') {
        void this.handleDecryptRequest(message);
        return;
      }

      if (message.type === 'error' && message.id) {
        const errorMessage = typeof message.error === 'string' ? message.error : 'Worker error';
        this.rejectPending(message.id, new Error(errorMessage));
        return;
      }

      if ('id' in message && typeof message.id === 'string') {
        this.resolvePending(message.id, message);
      }
    };

    this.worker.onerror = (event) => {
      this.workerReady = false;
      const errorMessage = event instanceof ErrorEvent ? event.message : 'Worker error';
      this.rejectAllPending(new Error(errorMessage));
    };
  }

  private async handleP2PFetch(
    requestId: string,
    hashHex: string,
    htl: number,
    peerId?: string,
  ): Promise<void> {
    if (!this.worker) return;
    const id = this.nextRequestId('p2p_fetch_result');
    const controller = new AbortController();
    this.activeP2PFetches.set(requestId, controller);
    try {
      if (!this.p2pProvider) {
        throw new Error('P2P provider is not configured');
      }
      const data = await this.p2pProvider.fetch(hashHex, peerId, htl, controller.signal);
      if (controller.signal.aborted || !this.worker) return;
      if (data !== null) {
        const transferableData = data.slice();
        this.worker.postMessage({
          type: 'p2pFetchResult',
          id,
          requestId,
          data: transferableData,
        } satisfies RelayWorkerRequest, [transferableData.buffer]);
        return;
      }
      this.worker.postMessage({ type: 'p2pFetchResult', id, requestId } satisfies RelayWorkerRequest);
    } catch (error) {
      if (controller.signal.aborted || !this.worker) return;
      this.worker.postMessage({
        type: 'p2pFetchResult',
        id,
        requestId,
        error: error instanceof Error ? error.message : String(error),
      } satisfies RelayWorkerRequest);
    } finally {
      this.activeP2PFetches.delete(requestId);
    }
  }

  private cancelP2PFetch(requestId: string): void {
    const controller = this.activeP2PFetches.get(requestId);
    if (!controller) return;
    this.activeP2PFetches.delete(requestId);
    controller.abort(new Error('P2P blob request was cancelled'));
  }

  private cancelAllP2PFetches(reason: Error): void {
    for (const controller of this.activeP2PFetches.values()) controller.abort(reason);
    this.activeP2PFetches.clear();
  }

  private async handleP2PPeerList(requestId: string): Promise<void> {
    if (!this.worker) return;
    const id = this.nextRequestId('p2p_peer_list_result');
    try {
      const peerIds = await this.p2pProvider?.listPeerIds?.() ?? [];
      this.worker.postMessage({
        type: 'p2pPeerListResult',
        id,
        requestId,
        peerIds: [...new Set(peerIds)],
      } satisfies RelayWorkerRequest);
    } catch (error) {
      this.worker.postMessage({
        type: 'p2pPeerListResult',
        id,
        requestId,
        error: error instanceof Error ? error.message : String(error),
      } satisfies RelayWorkerRequest);
    }
  }

  private getNostrExtension(): NostrExtension | null {
    if (typeof window === 'undefined') {
      return null;
    }

    return (window as typeof window & { nostr?: NostrExtension }).nostr ?? null;
  }

  private async handleSignRequest(message: SignEventMessage): Promise<void> {
    try {
      const nostr = this.getNostrExtension();
      if (!nostr?.signEvent) {
        throw new Error('NIP-07 extension not available');
      }

      const signed = await nostr.signEvent(message.event);
      this.worker?.postMessage({
        type: 'signed',
        id: message.id,
        event: signed,
      } satisfies RelayWorkerRequest);
    } catch (error) {
      this.worker?.postMessage({
        type: 'signed',
        id: message.id,
        error: error instanceof Error ? error.message : String(error),
      } satisfies RelayWorkerRequest);
    }
  }

  private async handleEncryptRequest(message: EncryptMessage): Promise<void> {
    try {
      const nostr = this.getNostrExtension();
      if (!nostr?.nip44?.encrypt) {
        throw new Error('NIP-44 encryption not available');
      }

      const ciphertext = await nostr.nip44.encrypt(message.pubkey, message.plaintext);
      this.worker?.postMessage({
        type: 'encrypted',
        id: message.id,
        ciphertext,
      } satisfies RelayWorkerRequest);
    } catch (error) {
      this.worker?.postMessage({
        type: 'encrypted',
        id: message.id,
        error: error instanceof Error ? error.message : String(error),
      } satisfies RelayWorkerRequest);
    }
  }

  private async handleDecryptRequest(message: DecryptMessage): Promise<void> {
    try {
      const nostr = this.getNostrExtension();
      if (!nostr?.nip44?.decrypt) {
        throw new Error('NIP-44 decryption not available');
      }

      const plaintext = await nostr.nip44.decrypt(message.pubkey, message.ciphertext);
      this.worker?.postMessage({
        type: 'decrypted',
        id: message.id,
        plaintext,
      } satisfies RelayWorkerRequest);
    } catch (error) {
      this.worker?.postMessage({
        type: 'decrypted',
        id: message.id,
        error: error instanceof Error ? error.message : String(error),
      } satisfies RelayWorkerRequest);
    }
  }

  private nextRequestId(prefix: string): string {
    if (typeof crypto !== 'undefined' && 'randomUUID' in crypto) {
      return `${prefix}_${crypto.randomUUID()}`;
    }
    return `${prefix}_${Date.now().toString(36)}_${Math.random().toString(36).slice(2)}`;
  }

  private resolvePending(id: string, message: RelayWorkerResponse): void {
    const pending = this.pendingRequests.get(id);
    if (!pending) return;
    clearTimeout(pending.timeoutId);
    pending.resolve(message);
    this.pendingRequests.delete(id);
  }

  private rejectPending(id: string, error: Error): void {
    const pending = this.pendingRequests.get(id);
    if (!pending) return;
    clearTimeout(pending.timeoutId);
    pending.reject(error);
    this.pendingRequests.delete(id);
  }

  private rejectAllPending(error: Error): void {
    for (const [id, pending] of this.pendingRequests.entries()) {
      clearTimeout(pending.timeoutId);
      pending.reject(error);
      this.pendingRequests.delete(id);
    }

    if (this.initPending) {
      clearTimeout(this.initPending.timeoutId);
      this.initPending.reject(error);
      this.initPending = null;
    }

    this.initPromise = null;
  }

  private async request(
    payload: RelayWorkerRequestPayload,
    timeoutMs = REQUEST_TIMEOUT_MS,
    transfer: Transferable[] = [],
    signal?: AbortSignal,
  ): Promise<RelayWorkerResponse> {
    await this.init();
    if (!this.worker) {
      throw new Error('Worker not initialized');
    }

    if (signal?.aborted) throw new DOMException('Worker request cancelled', 'AbortError');
    const id = this.nextRequestId(payload.type);
    const message = { ...payload, id } as RelayWorkerRequest;

    return new Promise<RelayWorkerResponse>((resolve, reject) => {
      const cleanup = () => { clearTimeout(timeoutId); signal?.removeEventListener('abort', abort); };
      const cancelRemote = () => {
        if (payload.type === 'query') this.worker?.postMessage({ type: 'cancelNostrQuery', id: this.nextRequestId('cancel_query'), requestId: id } satisfies RelayWorkerRequest);
      };
      const abort = () => {
        cleanup(); cancelRemote(); this.pendingRequests.delete(id);
        reject(new DOMException('Worker request cancelled', 'AbortError'));
      };
      const timeoutId = setTimeout(() => {
        cleanup(); cancelRemote(); this.pendingRequests.delete(id);
        reject(new Error(`Worker request timed out: ${payload.type}`));
      }, timeoutMs);
      this.pendingRequests.set(id, {
        resolve: (value) => { cleanup(); resolve(value); },
        reject: (error) => { cleanup(); reject(error); },
        timeoutId,
      });
      signal?.addEventListener('abort', abort, { once: true });
      this.worker?.postMessage(message, transfer);
    });
  }

  async registerMediaPort(port: MessagePort, debug?: boolean): Promise<void> {
    await this.init();
    if (!this.worker) {
      throw new Error('Worker not initialized');
    }

    this.worker.postMessage({ type: 'registerMediaPort', port, debug } as RelayWorkerRequest, [port]);
  }

  async getTreeRootInfo(npub: string, treeName: string): Promise<TreeRootInfo | null> {
    const res = await this.request({ type: 'getTreeRootInfo', npub, treeName });
    if (res.type !== 'treeRootInfo') {
      throw new Error('Unexpected tree root response');
    }
    if (res.error) {
      throw new Error(res.error);
    }
    return res.record ?? null;
  }

  async getPeerStats(): Promise<RelayPeerStats[]> {
    const res = await this.request({ type: 'getPeerStats' });
    if (res.type !== 'peerStats') {
      throw new Error('Unexpected peer stats response');
    }
    return res.stats ?? [];
  }

  async getRelayStats(): Promise<RelayStats[]> {
    const res = await this.request({ type: 'getRelayStats' });
    if (res.type !== 'relayStats') {
      throw new Error('Unexpected relay stats response');
    }
    return res.stats ?? [];
  }

  async setIdentity(pubkey: string, nsecHex?: string): Promise<void> {
    const res = await this.request({ type: 'setIdentity', pubkey, nsec: nsecHex });
    if (res.type !== 'void') {
      throw new Error('Unexpected setIdentity response');
    }
    if (res.error) {
      throw new Error(res.error);
    }
  }

  subscribeEvents(filters: NostrFilter[], handlers: RuntimeSubscriptionHandlers): RuntimeSubscription {
    const id = this.nextRequestId('nostr_sub');
    this.eventListeners.set(id, handlers);
    void this.init().then(() => {
      if (this.eventListeners.has(id)) this.worker?.postMessage({ type: 'subscribe', id, filters } satisfies RelayWorkerRequest);
    }).catch((error) => handlers.onError?.(error instanceof Error ? error : new Error(String(error))));
    return { close: () => {
      if (!this.eventListeners.delete(id)) return;
      if (this.workerReady) this.worker?.postMessage({ type: 'unsubscribe', id: this.nextRequestId('nostr_close'), subId: id } satisfies RelayWorkerRequest);
    } };
  }

  async queryEvents(filters: NostrFilter[], options: RuntimeQueryOptions = {}): Promise<RuntimeQueryResult> {
    if (options.signal?.aborted) throw new DOMException('Query cancelled', 'AbortError');
    const { signal, ...wireOptions } = options;
    const response = await this.request({ type: 'query', filters, options: wireOptions }, REQUEST_TIMEOUT_MS, [], signal);
    if (signal?.aborted) throw new DOMException('Query cancelled', 'AbortError');
    if (response.type !== 'nostrQuery' || !response.result) throw new Error('error' in response && response.error || 'Invalid event query response');
    return response.result;
  }

  async publishEvent(event: RelayWorkerSignedEvent): Promise<RuntimePublishResult> {
    const response = await this.request({ type: 'publish', event });
    if (response.type !== 'void' || response.error || !response.receipt) throw new Error('error' in response && response.error || 'Invalid event publication receipt');
    return response.receipt;
  }

  /** Seed the retained event cache without publishing or signing anything. */
  async ingestEvents(events: RelayWorkerSignedEvent[]): Promise<void> {
    const response = await this.request({ type: 'ingestEvents', events });
    if (response.type !== 'void' || response.error) throw new Error('error' in response && response.error || 'Event import failed');
  }

  /** Attach or detach the default external Nostr source (e.g. FIPS pubsub). */
  async setNostrSource(source: RuntimeSource | null): Promise<void> {
    const previousId = this.defaultNostrSourceId;
    if (source === null) {
      this.defaultNostrSourceId = null;
      if (previousId) await this.setNamedNostrSource(previousId, null);
      return;
    }
    this.defaultNostrSourceId = source.id;
    if (previousId && previousId !== source.id) {
      await this.setNamedNostrSource(previousId, null);
    }
    await this.setNamedNostrSource(source.id, source);
  }

  /** Attach or detach a named external Nostr source alongside other attached sources (e.g. `fips`, `hashtree-index`). */
  async setNamedNostrSource(sourceId: string, source: RuntimeSource | null): Promise<void> {
    const revision = (this.sourceRevisions.get(sourceId) ?? 0) + 1;
    this.sourceRevisions.set(sourceId, revision);
    await this.init();
    if (this.sourceRevisions.get(sourceId) !== revision) return;
    const previous = this.sourceBridges.get(sourceId);
    this.sourceBridges.delete(sourceId);
    if (previous) {
      previous.close();
      await this.request({ type: 'detachNostrSource', sourceId: previous.id });
    }
    if (!source || this.sourceRevisions.get(sourceId) !== revision) return;
    const channel = new MessageChannel();
    const close = serveNostrSource(channel.port1, source);
    const bridge = { id: sourceId, close };
    this.sourceBridges.set(sourceId, bridge);
    try {
      await this.request(
        { type: 'attachNostrSource', sourceId, port: channel.port2, publishAcceptance: source.publishAcceptance },
        REQUEST_TIMEOUT_MS,
        [channel.port2],
      );
    } catch (error) {
      close();
      if (this.sourceBridges.get(sourceId) === bridge) this.sourceBridges.delete(sourceId);
      throw error;
    }
  }

  setP2PProvider(provider: WorkerP2PProvider | null): void {
    this.cancelAllP2PFetches(new Error('P2P provider changed'));
    this.p2pProvider = provider;
    this.notifyP2PProviderState();
  }

  private notifyP2PProviderState(): void {
    if (!this.workerReady) return;
    const aggregateRouting = this.p2pProvider
      ? (this.p2pProvider.aggregateRouting === true || this.p2pProvider.listPeerIds === undefined)
      : false;
    this.worker?.postMessage({
      type: 'setP2PProviderState',
      id: this.nextRequestId('p2p_provider_state'),
      enabled: this.p2pProvider !== null,
      peerListSupported: this.p2pProvider?.listPeerIds !== undefined,
      aggregateRouting,
    } satisfies RelayWorkerRequest);
  }

  async setBlossomServers(
    servers: BlossomServerConfig[],
    options?: { discoverOwnServers?: boolean },
  ): Promise<void> {
    const res = await this.request({
      type: 'setBlossomServers',
      servers,
      ...(options?.discoverOwnServers !== undefined ? { discoverOwnServers: options.discoverOwnServers } : {}),
    });
    if (res.type !== 'void') {
      throw new Error('Unexpected setBlossomServers response');
    }
    if (res.error) {
      throw new Error(res.error);
    }
  }

  async setStorageMaxBytes(maxBytes: number): Promise<void> {
    const res = await this.request({ type: 'setStorageMaxBytes', maxBytes });
    if (res.type !== 'void') {
      throw new Error('Unexpected setStorageMaxBytes response');
    }
    if (res.error) {
      throw new Error(res.error);
    }
  }

  /** Relay changes revoke fixed HTTP bootstrap unless explicitly allowed again. */
  async setRelays(relays: string[], policy: { graphBootstrap?: boolean } = {}): Promise<void> {
    this.config.relays = [...relays];
    this.config.graphBootstrap = policy.graphBootstrap === true;
    const res = await this.request({ type: 'setRelays', relays, graphBootstrap: policy.graphBootstrap === true });
    if (res.type !== 'void') {
      throw new Error('Unexpected setRelays response');
    }
    if (res.error) {
      throw new Error(res.error);
    }
  }

  async subscribeTreeRoots(pubkey: string): Promise<void> {
    const res = await this.request({ type: 'subscribeTreeRoots', pubkey });
    if (res.type !== 'void') {
      throw new Error('Unexpected tree root subscribe response');
    }
    if (res.error) {
      throw new Error(res.error);
    }
  }

  async unsubscribeTreeRoots(pubkey: string): Promise<void> {
    const res = await this.request({ type: 'unsubscribeTreeRoots', pubkey });
    if (res.type !== 'void') {
      throw new Error('Unexpected tree root unsubscribe response');
    }
    if (res.error) {
      throw new Error(res.error);
    }
  }

  onTreeRootUpdate(listener: (update: TreeRootUpdate) => void): () => void {
    this.treeRootListeners.add(listener);
    return () => {
      this.treeRootListeners.delete(listener);
    };
  }

  onBlossomBandwidth(listener: (stats: BlossomBandwidthStats) => void): () => void {
    this.blossomBandwidthListeners.add(listener);
    return () => {
      this.blossomBandwidthListeners.delete(listener);
    };
  }

  onOwnBlossomServers(listener: (servers: string[]) => void): () => void {
    this.ownBlossomServersListeners.add(listener);
    return () => {
      this.ownBlossomServersListeners.delete(listener);
    };
  }

  async close(): Promise<void> {
    for (const [id, rev] of this.sourceRevisions) this.sourceRevisions.set(id, rev + 1);
    for (const bridge of this.sourceBridges.values()) bridge.close();
    this.sourceBridges.clear();
    this.defaultNostrSourceId = null;
    this.eventListeners.clear();
    try {
      const res = await this.request({ type: 'close' });
      if (res.type !== 'void' && res.type !== 'error') {
        throw new Error('Unexpected response for close');
      }
    } catch {
      // Ignore close errors and always terminate locally.
    }

    this.blossomBandwidthListeners.clear();
    this.ownBlossomServersListeners.clear();
    this.treeRootListeners.clear();
    this.cancelAllP2PFetches(new Error('Worker closed'));
    this.p2pProvider = null;
    this.worker?.terminate();
    this.worker = null;
    this.workerReady = false;
    this.initPromise = null;
    this.initPending = null;
    this.rejectAllPending(new Error('Worker closed'));
  }
}
