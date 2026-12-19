import { MemoryStore } from '@hashtree/core';
import type { FipsIdentity } from '@fips/core';
import { afterEach, describe, expect, it, vi } from 'vitest';

const fake = vi.hoisted(() => ({
  emitPeer: undefined as ((event: unknown) => void) | undefined,
  webRtcOptions: undefined as Record<string, unknown> | undefined,
  providerOptions: undefined as Record<string, unknown> | undefined,
  webSocketOptions: [] as Record<string, unknown>[],
}));

vi.mock('@fips/core', async (importOriginal) => ({
  ...await importOriginal<typeof import('@fips/core')>(),
  FipsNode: class {
    constructor(readonly options: Record<string, unknown>) {}
    on(_event: string, listener: (event: unknown) => void): () => void {
      fake.emitPeer = listener;
      return () => { fake.emitPeer = undefined; };
    }
    async start(): Promise<void> {}
    async stop(): Promise<void> {}
  },
  identityFromSecretKey: vi.fn(),
}));

vi.mock('@fips/transport-webrtc', () => ({
  WebRtcTransport: class {
    constructor(options: Record<string, unknown>) {
      fake.webRtcOptions = options;
    }
  },
}));

vi.mock('@fips/transport-websocket', () => ({
  WebSocketTransport: class {
    constructor(options: Record<string, unknown>) { fake.webSocketOptions.push(options); }
  },
}));

vi.mock('../src/workerProvider.js', () => ({
  createFipsWorkerP2PProvider: (options: Record<string, unknown>) => {
    fake.providerOptions = options;
    return {
    close: vi.fn(),
    discoverProviders: vi.fn(),
    fetch: vi.fn(),
    listPeerIds: vi.fn(() => []),
    };
  },
}));

import { createBrowserHashtreeFipsProvider } from '../src/browserProvider.js';
import { DEFAULT_FIPS_WEBSOCKET_SEED_URLS } from '../src/constants.js';

describe('browser Hashtree FIPS provider', () => {
  afterEach(() => {
    fake.webRtcOptions = undefined;
    fake.providerOptions = undefined;
    fake.webSocketOptions = [];
    vi.unstubAllGlobals();
  });

  it('passes inbound peer admission to WebRTC before accepting an offer', async () => {
    vi.stubGlobal('WebSocket', class {});
    vi.stubGlobal('RTCPeerConnection', class {});
    const allowIncomingPeer = vi.fn((peerId: string) => peerId === 'allowed-peer');
    const serveBlob = vi.fn(async () => null);
    const getUploadLimitBytesPerSecond = () => 1024;

    const provider = await createBrowserHashtreeFipsProvider({
      relays: ['wss://relay.example'],
      localStore: new MemoryStore(),
      identity: identity(),
      allowIncomingPeer,
      serveBlob,
      getUploadLimitBytesPerSecond,
    });

    expect(fake.webRtcOptions?.allowIncomingPeer).toBe(allowIncomingPeer);
    expect(fake.providerOptions).toMatchObject({ allowIncomingPeer, serveBlob, getUploadLimitBytesPerSecond });
    expect(fake.webSocketOptions[0]?.seedUrls).toEqual(DEFAULT_FIPS_WEBSOCKET_SEED_URLS);
    expect(provider.webSocketTransport).toBeDefined();
    await provider.stop();
  });

  it('retains an authenticated peer while either carrier is connected', async () => {
    vi.stubGlobal('WebSocket', class {});
    vi.stubGlobal('RTCPeerConnection', class {});
    const provider = await createBrowserHashtreeFipsProvider({
      relays: ['wss://relay.example'], localStore: new MemoryStore(), identity: identity(),
    });
    expect(Reflect.get(provider.node, 'options').sharing).toBe(provider.peerResourceBudget.sharing);
    const peerId = '11'.repeat(32);
    const rtc = { peerId, remotePubkey: `02${peerId}`, remoteAddr: { transport: 'webrtc', addr: 'rtc' } };
    const ws = { remotePubkey: `03${peerId}`, remoteAddr: { transport: 'websocket', addr: 'ws' } };
    try {
      fake.emitPeer!({ ...rtc, state: 'connected' });
      fake.emitPeer!({ ...ws, state: 'connected' });
      expect(provider.listConnectedPeerIds()).toEqual([rtc.remotePubkey]);
      fake.emitPeer!({ ...rtc, state: 'disconnected' });
      expect(provider.listConnectedPeerIds()).toEqual([ws.remotePubkey]);
      fake.emitPeer!({ ...ws, state: 'disconnected' });
      expect(provider.listConnectedPeerIds()).toEqual([]);
    } finally {
      await provider.stop();
    }
  });

  it('keeps WebRTC and the chosen relay when explicit seeds and STUN are empty', async () => {
    vi.stubGlobal('WebSocket', class {});
    vi.stubGlobal('RTCPeerConnection', class {});
    const provider = await createBrowserHashtreeFipsProvider({
      relays: [' ws://127.0.0.1:18123/ '], localStore: new MemoryStore(), identity: identity(),
      websocketSeedUrls: [], stunServers: [],
    });
    expect(fake.webSocketOptions).toEqual([]);
    expect(provider.webSocketTransport).toBeUndefined();
    expect(provider.webRtcTransport).toBeDefined();
    expect(fake.webRtcOptions).toMatchObject({ relays: ['ws://127.0.0.1:18123'], stunServers: [] });
    await provider.stop();
  });

  it('exposes aggregateRouting and keeps P2PBlobRouter + HTL 4 active with readLocalBlob', async () => {
    vi.stubGlobal('WebSocket', class {});
    vi.stubGlobal('RTCPeerConnection', class {});
    const readLocalBlob = vi.fn(async () => null);
    const provider = await createBrowserHashtreeFipsProvider({
      relays: ['wss://relay.example'],
      localStore: new MemoryStore(),
      identity: identity(),
      readLocalBlob,
    });
    expect(provider.aggregateRouting).toBe(true);
    expect(fake.webRtcOptions?.iceGatherTimeoutMs).toBe(2_500);
    expect(fake.providerOptions?.discoveredHtl).toBe(4);
    await provider.stop();
  });

  it('keeps explicit empty relays when an application supplies discovery', async () => {
    vi.stubGlobal('WebSocket', class {});
    vi.stubGlobal('RTCPeerConnection', class {});
    const discoveryProvider = { publish: vi.fn(), subscribe: vi.fn() };
    const provider = await createBrowserHashtreeFipsProvider({
      relays: [], discoveryProvider, localStore: new MemoryStore(), identity: identity(),
      websocketSeedUrls: [], stunServers: [],
    });
    expect(fake.webRtcOptions).toMatchObject({ relays: [], discoveryProvider, stunServers: [] });
    expect(fake.webSocketOptions).toEqual([]);
    await provider.stop();
  });

  it('preserves the no-relay/no-discovery error before starting any transport', async () => {
    vi.stubGlobal('WebSocket', class {});
    vi.stubGlobal('RTCPeerConnection', class {});
    await expect(createBrowserHashtreeFipsProvider({
      relays: [], localStore: new MemoryStore(), identity: identity(), websocketSeedUrls: [],
    })).rejects.toThrow('at least one Nostr relay');
    expect(fake.webSocketOptions).toEqual([]);
    expect(fake.webRtcOptions).toBeUndefined();
  });

  it('preserves the blank-only seed error and rejects malformed relay configuration before transports', async () => {
    vi.stubGlobal('WebSocket', class {});
    vi.stubGlobal('RTCPeerConnection', class {});
    const options = { relays: ['wss://relay.example'], localStore: new MemoryStore(), identity: identity() };
    await expect(createBrowserHashtreeFipsProvider({ ...options, websocketSeedUrls: ['  '] }))
      .rejects.toThrow('at least one WebSocket bootstrap seed');
    for (const relays of [['not a url'], ['https://relay.example']]) {
      await expect(createBrowserHashtreeFipsProvider({ ...options, relays, websocketSeedUrls: [] }))
        .rejects.toThrow();
    }
    expect(fake.webSocketOptions).toEqual([]);
    expect(fake.webRtcOptions).toBeUndefined();
  });
});

function identity(): FipsIdentity {
  return {
    secretKey: new Uint8Array(32).fill(1),
    publicKey: new Uint8Array(33).fill(2),
    xOnlyPubkey: new Uint8Array(32).fill(3),
  };
}
