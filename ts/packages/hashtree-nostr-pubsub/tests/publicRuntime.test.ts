import { afterEach, describe, expect, it, vi } from 'vitest';
import { WebSocketServer, type WebSocket } from 'ws';
import { MemoryStore, toHex } from '@hashtree/core';
import { NostrEventStore } from '@hashtree/nostr';
import { finalizeEvent, generateSecretKey, type Event, type Filter } from 'nostr-tools';
import { matchFilters } from 'nostr-tools/filter';
import { createNostrRuntime } from '../src/index.js';

const archive = '2431b9cfad1ed9d0e5fb6204931784fab5eb7e77110e29c07a243e772cd34041';
const key = generateSecretKey();
const close: Array<() => Promise<void>> = [];
afterEach(async () => { while (close.length) await close.pop()!(); });

async function relay(events: Event[], { silent = false } = {}) {
  const requests: Filter[] = [];
  const subscriptions = new Map<WebSocket, Map<string, Filter[]>>();
  const server = new WebSocketServer({ host: '127.0.0.1', port: 0 });
  await new Promise<void>(resolve => server.once('listening', resolve));
  const address = server.address();
  if (!address || typeof address === 'string') throw new Error('Expected TCP');
  server.on('connection', socket => {
    const active = new Map<string, Filter[]>();
    subscriptions.set(socket, active);
    socket.on('close', () => subscriptions.delete(socket));
    socket.on('message', data => {
      const [type, id, ...filters] = JSON.parse(data.toString());
      if (type === 'CLOSE') active.delete(id);
      if (type !== 'REQ') return;
      active.set(id, filters);
      requests.push(...filters);
      if (silent) return;
      for (const event of events) {
        if (matchFilters(filters, event)) socket.send(JSON.stringify(['EVENT', id, event]));
      }
      socket.send(JSON.stringify(['EOSE', id]));
    });
  });
  close.push(async () => {
    for (const client of server.clients) client.terminate();
    await new Promise<void>(resolve => server.close(() => resolve()));
  });
  function announce(event: Event) {
    for (const [socket, active] of subscriptions) {
      for (const [id, filters] of active) {
        if (matchFilters(filters, event)) socket.send(JSON.stringify(['EVENT', id, event]));
      }
    }
  }
  return { url: `ws://127.0.0.1:${address.port}/`, requests, announce };
}

function note(content: string, secret = key) {
  return finalizeEvent({ kind: 1, created_at: 1700000000, tags: [], content }, secret);
}

async function indexRoot(store: MemoryStore, events: Event[], secret = key, createdAt = 1700000000) {
  const root = await new NostrEventStore(store).build(null, events);
  if (!root) throw new Error('Expected an index root');
  return finalizeEvent({
    kind: 30064, created_at: createdAt, content: '',
    tags: [['d', 'nostr-event-index/catalog'], ['l', 'hashtree'], ['l', 'nostr-event-index'],
      ['hash', toHex(root.hash)], ...(root.key ? [['key', toHex(root.key)]] : [])],
  }, secret);
}

describe('ordinary public reads', () => {
  it('discovers the default coordinate, combines relay and index results, and deduplicates', async () => {
    const indexed = note('archive only'), live = note('relay only'), shared = note('both');
    const store = new MemoryStore();
    const root = await new NostrEventStore(store).build(null, [indexed, shared]);
    if (!root) throw new Error('Expected an index root');
    const announcement = finalizeEvent({
      kind: 30064, created_at: 1700000000, content: '',
      tags: [['d', 'nostr-event-index/catalog'], ['l', 'hashtree'], ['l', 'nostr-event-index'],
        ['hash', toHex(root.hash)], ...(root.key ? [['key', toHex(root.key)]] : [])],
    }, key);
    const network = await relay([announcement, live, shared]);
    const runtime = createNostrRuntime({
      relays: [network.url], indexStore: store, additionalIndexAuthors: [announcement.pubkey],
    });
    close.push(() => runtime.close());
    const { events } = await runtime.query([{ kinds: [1] }]);
    expect(events.map(event => event.id).sort()).toEqual([indexed.id, live.id, shared.id].sort());
    expect(network.requests).toContainEqual({ kinds: [30064], authors: [archive], '#d': ['nostr-event-index'] });
  });

  it('uses a root announced after an empty history and follows its replacement', async () => {
    const store = new MemoryStore();
    const network = await relay([]);
    const author = note('author').pubkey;
    const runtime = createNostrRuntime({ relays: [network.url], indexStore: store, additionalIndexAuthors: [author] });
    close.push(() => runtime.close());
    const filters = [{ kinds: [1] }];
    expect((await runtime.query(filters)).events).toEqual([]);
    const initial = note('first archive'), replacement = note('next archive');
    for (const [version, event] of [initial, replacement].entries()) {
      const root = await new NostrEventStore(store).add(null, event);
      network.announce(finalizeEvent({
        kind: 30064, created_at: 1700000000 + version, content: '',
        tags: [['d', 'nostr-event-index/catalog'], ['l', 'hashtree'], ['l', 'nostr-event-index'],
          ['hash', toHex(root.hash)], ...(root.key ? [['key', toHex(root.key)]] : [])],
      }, key));
      await vi.waitFor(async () => {
        const { events } = await runtime.query(filters, { cache: 'network-only' });
        expect(events.map(item => item.id)).toEqual([event.id]);
      });
    }
    expect(network.requests.filter(filter => filter.authors?.includes(archive))).toHaveLength(1);
  });

  it('keeps explicitly scoped reads private and reports an unreachable index on ordinary reads', async () => {
    const network = await relay([note('relay only')]);
    const runtime = createNostrRuntime({ relays: [network.url] });
    close.push(() => runtime.close());
    await runtime.query([{ kinds: [1] }], { cache: 'cache-only' });
    expect(network.requests).toEqual([]);
    const scoped = await runtime.query([{ kinds: [1] }], { relays: [network.url], cache: 'network-only' });
    expect(scoped.events).toHaveLength(1);
    expect(network.requests.some(filter => filter.kinds?.includes(30064))).toBe(false);
    const ordinary = await runtime.query([{ kinds: [1] }]);
    expect(ordinary.events).toHaveLength(1);
    expect(ordinary.sources).toContainEqual(expect.objectContaining({ id: 'hashtree-index', complete: false }));
    expect(network.requests).toContainEqual({ kinds: [30064], authors: [archive], '#d': ['nostr-event-index'] });
  });

  it('reads the index after most relays answer and a silent relay later adds a partition', async () => {
    const store = new MemoryStore();
    const indexed = note('indexed');
    const network = await relay([await indexRoot(store, [indexed])]);
    const silent = await relay([], { silent: true });
    const otherKey = generateSecretKey();
    const runtime = createNostrRuntime({
      relays: [network.url, silent.url], indexStore: store,
      additionalIndexAuthors: [indexed.pubkey, note('other', otherKey).pubkey],
    });
    close.push(() => runtime.close());
    const indexOnly = { relays: [], sources: ['hashtree-index'], cache: 'network-only' } as const;
    const started = Date.now();
    const first = await runtime.query([{ kinds: [1] }], indexOnly);
    expect(Date.now() - started).toBeLessThan(2000);
    expect(first.events.map(event => event.id)).toEqual([indexed.id]);
    await vi.waitFor(() => expect(silent.requests).toContainEqual(expect.objectContaining({ '#l': ['nostr-event-index'] })));

    const late = note('late', otherKey);
    silent.announce(await indexRoot(store, [late], otherKey));
    await vi.waitFor(async () => {
      const { events } = await runtime.query([{ kinds: [1] }], indexOnly);
      expect(events.map(event => event.id).sort()).toEqual([indexed.id, late.id].sort());
    });
  });
});
