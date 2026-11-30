import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { MemoryStore, fromHex, toHex, type CID } from '@hashtree/core';
import { createNostrRuntime } from 'nostr-pubsub';
import { finalizeEvent, generateSecretKey, getPublicKey } from 'nostr-tools/pure';
import { HASHTREE_ROOT_KIND } from '@hashtree/nostr';

const decodeMock = vi.hoisted(() => vi.fn());
const socketPlanMock = vi.hoisted(() => vi.fn());
const socketSendMock = vi.hoisted(() => vi.fn());
const socketCloseMock = vi.hoisted(() => vi.fn());

vi.mock('nostr-tools', () => ({
  nip19: {
    decode: (...args: Parameters<typeof decodeMock>) => decodeMock(...args),
  },
}));

import {
  resolveRootPathFromRelays,
  watchRootPathFromRelays,
} from '../src/capabilities/rootResolver.js';
import { clearMemoryCache, getCachedRootInfo, initTreeRootCache, setCachedRoot } from '../src/relay/treeRootCache.js';

const NPUB = 'npub1g53mukxnjkcmr94fhryzkqutdz2ukq4ks0gvy5af25rgmwsl4ngq43drvk';
const SECRET_KEY = generateSecretKey();
const PUBKEY = getPublicKey(SECRET_KEY);
const ROOT_HASH = '2'.repeat(64);
const UPDATED_HASH = '3'.repeat(64);
const LINK_KEY = '5'.repeat(64);
const CHILD: CID = { hash: Uint8Array.from({ length: 32 }, (_, index) => index + 1) };

class FakeWebSocket {
  static readonly OPEN = 1;

  readonly url: string;
  readyState = FakeWebSocket.OPEN;
  onopen: ((event: Event) => void) | null = null;
  onmessage: ((event: MessageEvent) => void) | null = null;
  onerror: ((event: Event) => void) | null = null;

  constructor(url: string) {
    this.url = url;
    queueMicrotask(() => {
      this.onopen?.(new Event('open'));
      socketPlanMock(this, url);
    });
  }

  send(data: string): void {
    socketSendMock(this.url, data);
  }

  close(): void {
    socketCloseMock(this.url);
  }

  emitMessage(message: unknown[]): void {
    this.onmessage?.({ data: JSON.stringify(message) } as MessageEvent);
  }
}

function makeEvent(treeName: string, hash: string, createdAt = 1_700_000_000, key?: string, secretKey = SECRET_KEY) {
  return finalizeEvent({
    kind: HASHTREE_ROOT_KIND,
    content: '',
    tags: [
      ['d', treeName],
      ['l', 'hashtree'],
      ['hash', hash],
      ...(key ? [['key', key]] : []),
    ],
    created_at: createdAt,
  }, secretKey);
}

describe('rootResolver capability', () => {
  beforeEach(() => {
    decodeMock.mockReset();
    socketPlanMock.mockReset();
    socketSendMock.mockReset();
    socketCloseMock.mockReset();
    clearMemoryCache();
    initTreeRootCache(new MemoryStore());
    Object.defineProperty(globalThis, 'WebSocket', {
      configurable: true,
      writable: true,
      value: FakeWebSocket,
    });
  });

  afterEach(() => {
    vi.useRealTimers();
    // @ts-expect-error test cleanup
    delete globalThis.WebSocket;
  });

  it('resolves cached events and watches updates through the supplied runtime without extra sockets', async () => {
    const runtime = createNostrRuntime({ relays: [] });
    const key = generateSecretKey();
    const signRoot = (hash: string, timestamp: number) => finalizeEvent({
      kind: HASHTREE_ROOT_KIND, created_at: timestamp, content: '',
      tags: [['d', 'runtime-catalog'], ['l', 'hashtree'], ['hash', hash]],
    }, key);
    const initial = signRoot(ROOT_HASH, 1700000000);
    decodeMock.mockReturnValue({ type: 'npub', data: initial.pubkey });
    await runtime.ingest(initial, 'fixture');
    const resolvePath = vi.fn(async () => ({ cid: CHILD, name: 'song' }));
    const subscribe = runtime.subscribe.bind(runtime);
    try {
      const resolved = await resolveRootPathFromRelays({ resolvePath }, [], NPUB, 'runtime-catalog/song', 100, 1, subscribe);
      expect(resolved).toEqual(CHILD);
      expect(resolvePath).toHaveBeenCalledWith({ hash: fromHex(ROOT_HASH) }, ['song']);
      const updated = vi.fn();
      const watch = await watchRootPathFromRelays({ resolvePath }, [], NPUB, 'runtime-catalog', updated, 100, 1, subscribe);
      expect(toHex(watch.initialCid!.hash)).toBe(ROOT_HASH);
      await runtime.ingest(signRoot(UPDATED_HASH, 1700000001), 'fixture');
      await vi.waitFor(() => expect(updated).toHaveBeenCalledWith({ hash: fromHex(UPDATED_HASH) }));
      await watch.close();
      await runtime.ingest(signRoot('9'.repeat(64), 1700000002), 'fixture');
      expect(updated).toHaveBeenCalledTimes(1);
      expect(socketSendMock).not.toHaveBeenCalled();
      expect(socketPlanMock).not.toHaveBeenCalled();
    } finally { await runtime.close(); }
  });

  it('returns a tree root without resolving a subpath', async () => {
    decodeMock.mockReturnValue({ type: 'npub', data: PUBKEY });
    socketPlanMock.mockImplementation((socket: FakeWebSocket, url: string) => {
      if (url === 'wss://relay.example') {
        const requestMessages = socketSendMock.mock.calls
          .filter(([relayUrl]) => relayUrl === 'wss://relay.example')
          .map(([, data]) => JSON.parse(data as string));
        const request = requestMessages[requestMessages.length - 1];
        socket.emitMessage(['EVENT', request[1], makeEvent('audio-catalog', ROOT_HASH)]);
      }
    });

    const resolvePath = vi.fn();
    const resolved = await resolveRootPathFromRelays({ resolvePath }, ['wss://relay.example'], NPUB, 'audio-catalog');

    expect(toHex(resolved!.hash)).toBe(ROOT_HASH);
    expect(resolvePath).not.toHaveBeenCalled();
    expect(socketSendMock).toHaveBeenCalled();
  });

  it('does not append default relays when explicit relays are provided', async () => {
    decodeMock.mockReturnValue({ type: 'npub', data: PUBKEY });
    socketPlanMock.mockImplementation((socket: FakeWebSocket, url: string) => {
      if (url !== 'wss://relay.only') {
        return;
      }
      const requestMessages = socketSendMock.mock.calls
        .filter(([relayUrl]) => relayUrl === 'wss://relay.only')
        .map(([, data]) => JSON.parse(data as string));
      const request = requestMessages[requestMessages.length - 1];
      socket.emitMessage(['EVENT', request[1], makeEvent('audio-catalog', ROOT_HASH)]);
    });

    const resolved = await resolveRootPathFromRelays(
      { resolvePath: vi.fn() },
      ['wss://relay.only'],
      NPUB,
      'audio-catalog',
    );

    expect(toHex(resolved!.hash)).toBe(ROOT_HASH);
    expect([...new Set(socketSendMock.mock.calls.map(([relayUrl]) => relayUrl))]).toEqual(['wss://relay.only']);
  });

  it('uses public defaults only when relay configuration is absent', async () => {
    decodeMock.mockReturnValue({ type: 'npub', data: PUBKEY });
    for (const configured of [undefined, [], ['  '], ['wss://relay.only']]) {
      socketPlanMock.mockClear();
      socketSendMock.mockClear();
      const resolved = await resolveRootPathFromRelays(
        { resolvePath: vi.fn() }, configured, NPUB, 'missing-root', 10, 1,
      );
      expect(resolved).toBeNull();
      const selected = socketPlanMock.mock.calls.map(([, url]) => url);
      if (configured === undefined) {
        expect(selected[0]).toBe('wss://relay.ditto.pub');
        expect(selected).toContain('wss://relay.damus.io');
      } else {
        expect(selected).toEqual(configured.map(value => value.trim()).filter(Boolean));
      }
    }
  });

  it('keeps empty root-watch relay choices offline', async () => {
    decodeMock.mockReturnValue({ type: 'npub', data: PUBKEY });
    const watch = await watchRootPathFromRelays(
      { resolvePath: vi.fn() }, [], NPUB, 'missing-root', vi.fn(), 10, 1,
    );
    expect(watch.initialCid).toBeNull();
    await watch.close();
    expect(socketPlanMock).not.toHaveBeenCalled();
    expect(socketSendMock).not.toHaveBeenCalled();
  });

  it('returns a cached tree root without opening relay subscriptions', async () => {
    decodeMock.mockReturnValue({ type: 'npub', data: PUBKEY });
    await setCachedRoot(NPUB, 'audio-catalog', { hash: fromHex(ROOT_HASH) });

    const resolvePath = vi.fn();
    const resolved = await resolveRootPathFromRelays(
      { resolvePath },
      ['wss://relay.example'],
      NPUB,
      'audio-catalog',
    );

    expect(toHex(resolved!.hash)).toBe(ROOT_HASH);
    expect(resolvePath).not.toHaveBeenCalled();
    expect(socketSendMock).not.toHaveBeenCalled();
  });

  it('refreshes cached keyed roots when relays publish a newer public event for the same hash', async () => {
    decodeMock.mockReturnValue({ type: 'npub', data: PUBKEY });
    await setCachedRoot(NPUB, 'audio-catalog', { hash: fromHex(ROOT_HASH), key: fromHex(LINK_KEY) }, 'public', {
      updatedAt: 100,
      eventId: 'a'.repeat(64),
    });

    socketPlanMock.mockImplementation((socket: FakeWebSocket, url: string) => {
      if (url !== 'wss://relay.example') {
        return;
      }
      const requestMessages = socketSendMock.mock.calls
        .filter(([relayUrl]) => relayUrl === 'wss://relay.example')
        .map(([, data]) => JSON.parse(data as string));
      const request = requestMessages[requestMessages.length - 1];
      socket.emitMessage(['EVENT', request[1], makeEvent('audio-catalog', ROOT_HASH, 200)]);
    });

    const resolved = await resolveRootPathFromRelays(
      { resolvePath: vi.fn() },
      ['wss://relay.example'],
      NPUB,
      'audio-catalog',
      500,
      20,
    );

    expect(toHex(resolved!.hash)).toBe(ROOT_HASH);
    expect(resolved?.key).toBeUndefined();
    expect(socketSendMock).toHaveBeenCalled();
    const cached = await getCachedRootInfo(NPUB, 'audio-catalog');
    expect(cached?.key).toBeUndefined();
  });

  it('resolves a subpath from the fetched tree root', async () => {
    decodeMock.mockReturnValue({ type: 'npub', data: PUBKEY });
    socketPlanMock.mockImplementation((socket: FakeWebSocket, url: string) => {
      if (url === 'wss://relay.example') {
        const requestMessages = socketSendMock.mock.calls
          .filter(([relayUrl]) => relayUrl === 'wss://relay.example')
          .map(([, data]) => JSON.parse(data as string));
        const request = requestMessages[requestMessages.length - 1];
        const requestedTreeName = request?.[2]?.['#d']?.[0];
        if (requestedTreeName === 'audio-catalog') {
          socket.emitMessage(['EVENT', request[1], makeEvent('audio-catalog', ROOT_HASH)]);
        }
      }
    });

    const resolvePath = vi.fn().mockResolvedValue({ cid: CHILD });
    const resolved = await resolveRootPathFromRelays(
      { resolvePath },
      ['wss://relay.example'],
      NPUB,
      'audio-catalog/root.json',
      1_234,
    );

    expect(resolved).toEqual(CHILD);
    expect(resolvePath).toHaveBeenCalledTimes(1);
    expect(resolvePath).toHaveBeenCalledWith(
      expect.objectContaining({ hash: expect.any(Uint8Array) }),
      ['root.json'],
    );
    expect(toHex((resolvePath.mock.calls[0]![0] as CID).hash)).toBe(ROOT_HASH);
    expect(socketSendMock).toHaveBeenCalled();
  });

  it('resolves a subpath from a cached tree root without opening relay subscriptions', async () => {
    decodeMock.mockReturnValue({ type: 'npub', data: PUBKEY });
    await setCachedRoot(NPUB, 'audio-catalog', { hash: fromHex(ROOT_HASH) });

    const resolvePath = vi.fn().mockResolvedValue({ cid: CHILD });
    const resolved = await resolveRootPathFromRelays(
      { resolvePath },
      ['wss://relay.example'],
      NPUB,
      'audio-catalog/root.json',
    );

    expect(resolved).toEqual(CHILD);
    expect(resolvePath).toHaveBeenCalledTimes(1);
    expect(resolvePath).toHaveBeenCalledWith(expect.objectContaining({ hash: expect.any(Uint8Array) }), ['root.json']);
    expect(toHex((resolvePath.mock.calls[0]![0] as CID).hash)).toBe(ROOT_HASH);
    expect(socketSendMock).not.toHaveBeenCalled();
  });

  it('waits for a newer event that arrives before the query window closes', async () => {
    decodeMock.mockReturnValue({ type: 'npub', data: PUBKEY });
    socketPlanMock.mockImplementation((socket: FakeWebSocket, url: string) => {
      if (url !== 'wss://relay.example') {
        return;
      }
      const requestMessages = socketSendMock.mock.calls
        .filter(([relayUrl]) => relayUrl === 'wss://relay.example')
        .map(([, data]) => JSON.parse(data as string));
      const request = requestMessages[requestMessages.length - 1];
      socket.emitMessage(['EVENT', request[1], makeEvent('audio-catalog', ROOT_HASH, 100)]);
      setTimeout(() => {
        socket.emitMessage(['EVENT', request[1], makeEvent('audio-catalog', UPDATED_HASH, 200)]);
      }, 20);
    });

    const resolvePromise = resolveRootPathFromRelays(
      { resolvePath: vi.fn() },
      ['wss://relay.example'],
      NPUB,
      'audio-catalog',
      200,
      50,
    );

    const resolved = await resolvePromise;

    expect(toHex(resolved!.hash)).toBe(UPDATED_HASH);
    expect(socketSendMock).toHaveBeenCalled();
  });

  it('resolves the lowest-id root when same-second events arrive high-id first', async () => {
    decodeMock.mockReturnValue({ type: 'npub', data: PUBKEY });
    const firstEvent = makeEvent('audio-catalog', 'f'.repeat(64), 100);
    const secondEvent = makeEvent('audio-catalog', '0'.repeat(64), 100);
    const [lowEvent, highEvent] = firstEvent.id < secondEvent.id
      ? [firstEvent, secondEvent]
      : [secondEvent, firstEvent];
    const expectedHash = lowEvent.tags.find((tag) => tag[0] === 'hash')?.[1];
    socketPlanMock.mockImplementation((socket: FakeWebSocket, url: string) => {
      if (url !== 'wss://relay.example') {
        return;
      }
      const requestMessages = socketSendMock.mock.calls
        .filter(([relayUrl]) => relayUrl === 'wss://relay.example')
        .map(([, data]) => JSON.parse(data as string));
      const request = requestMessages[requestMessages.length - 1];
      socket.emitMessage(['EVENT', request[1], highEvent]);
      socket.emitMessage(['EVENT', request[1], lowEvent]);
    });

    const resolved = await resolveRootPathFromRelays(
      { resolvePath: vi.fn() },
      ['wss://relay.example'],
      NPUB,
      'audio-catalog',
      200,
      20,
    );

    expect(toHex(resolved!.hash)).toBe(expectedHash);
  });

  it('rejects forged signatures and cross-author spoofed events from relays', async () => {
    decodeMock.mockReturnValue({ type: 'npub', data: PUBKEY });
    const attackerKey = generateSecretKey();
    const spoofedAuthor = makeEvent('audio-catalog', UPDATED_HASH, 200, undefined, attackerKey);
    const forgedSig = { ...makeEvent('audio-catalog', UPDATED_HASH, 300), sig: 'f'.repeat(128) };
    const valid = makeEvent('audio-catalog', ROOT_HASH, 100);
    socketPlanMock.mockImplementation((socket: FakeWebSocket, url: string) => {
      if (url !== 'wss://relay.example') {
        return;
      }
      const requestMessages = socketSendMock.mock.calls
        .filter(([relayUrl]) => relayUrl === 'wss://relay.example')
        .map(([, data]) => JSON.parse(data as string));
      const request = requestMessages[requestMessages.length - 1];
      socket.emitMessage(['EVENT', request[1], spoofedAuthor]);
      socket.emitMessage(['EVENT', request[1], forgedSig]);
      socket.emitMessage(['EVENT', request[1], valid]);
    });

    const resolved = await resolveRootPathFromRelays(
      { resolvePath: vi.fn() },
      ['wss://relay.example'],
      NPUB,
      'audio-catalog',
      200,
      20,
    );

    expect(toHex(resolved!.hash)).toBe(ROOT_HASH);
  });

  it('returns a cached initial root immediately for live watches', async () => {
    decodeMock.mockReturnValue({ type: 'npub', data: PUBKEY });
    await setCachedRoot(NPUB, 'audio-catalog', { hash: fromHex(ROOT_HASH) });

    const onUpdate = vi.fn();
    const watch = await watchRootPathFromRelays(
      { resolvePath: vi.fn() },
      ['wss://relay.example'],
      NPUB,
      'audio-catalog',
      onUpdate,
    );

    expect(toHex(watch.initialCid!.hash)).toBe(ROOT_HASH);
    await Promise.resolve();
    expect(socketSendMock).toHaveBeenCalled();
    expect(onUpdate).not.toHaveBeenCalled();

    await watch.close();
  });

  it('fetches an initial root for live watches when the cache is empty', async () => {
    decodeMock.mockReturnValue({ type: 'npub', data: PUBKEY });
    socketPlanMock.mockImplementation((socket: FakeWebSocket, url: string) => {
      if (url !== 'wss://relay.example') {
        return;
      }

      const requestMessages = socketSendMock.mock.calls
        .filter(([relayUrl]) => relayUrl === 'wss://relay.example')
        .map(([, data]) => JSON.parse(data as string));
      const request = requestMessages[requestMessages.length - 1];
      socket.emitMessage(['EVENT', request[1], makeEvent('audio-catalog', ROOT_HASH)]);
    });

    const onUpdate = vi.fn();
    const watch = await watchRootPathFromRelays(
      { resolvePath: vi.fn() },
      ['wss://relay.example'],
      NPUB,
      'audio-catalog',
      onUpdate,
      200,
      20,
    );

    expect(toHex(watch.initialCid!.hash)).toBe(ROOT_HASH);
    expect(socketSendMock).toHaveBeenCalled();
    expect(onUpdate).not.toHaveBeenCalled();

    await watch.close();
  });
});
