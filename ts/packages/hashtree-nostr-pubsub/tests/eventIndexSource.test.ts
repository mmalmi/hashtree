import { describe, expect, it, vi } from 'vitest';
import { MemoryStore, toHex } from '@hashtree/core';
import { HASHTREE_ROOT_KIND, NostrEventStore } from '@hashtree/nostr';
import { finalizeEvent, generateSecretKey } from 'nostr-tools/pure';
import { createHashtreeEventIndexSource, createNostrRuntime } from '../src/index.js';

describe('createHashtreeEventIndexSource & relay-free index root discovery', () => {
  it('queries passively observed peer nostr-event-index roots with zero relays and rejects private/recursive filters', async () => {
    const baseStore = new MemoryStore();
    const getSpy = vi.spyOn(baseStore, 'get');
    const peerKey = generateSecretKey();
    const note = finalizeEvent({
      kind: 1,
      created_at: 1_700_000_010,
      tags: [],
      content: 'peer-indexed-note',
    }, peerKey);
    const repo = finalizeEvent({
      kind: 30078,
      created_at: 1_700_000_011,
      tags: [['d', 'my-repo'], ['l', 'hashtree']],
      content: '',
    }, peerKey);

    const root = await new NostrEventStore(baseStore).build(null, [note, repo]);
    expect(root).not.toBeNull();
    const rootEvent = finalizeEvent({
      kind: HASHTREE_ROOT_KIND,
      created_at: 1_700_000_020,
      tags: [
        ['d', 'nostr-event-index'],
        ['l', 'hashtree'],
        ['l', 'nostr-event-index'],
        ['hash', toHex(root!.hash)],
        ...(root!.key ? [['key', toHex(root!.key)]] : []),
      ],
      content: '',
    }, peerKey);

    const source = createHashtreeEventIndexSource({ store: baseStore });
    expect(source.supports!([{ kinds: [1059], '#p': [note.pubkey] }])).toBe(false);
    expect(source.supports!([{ kinds: [20001] }])).toBe(false);
    expect(source.supports!([{ kinds: [HASHTREE_ROOT_KIND], '#d': ['nostr-event-index'] }])).toBe(false);
    expect(source.supports!([{}])).toBe(false);
    expect(source.supports!([{ kinds: [1], authors: [note.pubkey] }])).toBe(true);

    expect(source.observeRootEvent(rootEvent)).toBe(true);
    expect(source.listPartitions()).toHaveLength(1);

    const report1 = await source.query!([{ kinds: [1], authors: [note.pubkey] }]);
    expect(report1.events.map((e) => e.event.id)).toEqual([note.id]);

    const callsAfterFirst = getSpy.mock.calls.length;
    const report2 = await source.query!([{ kinds: [1], authors: [note.pubkey] }]);
    expect(report2.events.map((e) => e.event.id)).toEqual([note.id]);
    // Bounded LRU block cache eliminates repeat reads on hot queries.
    expect(getSpy.mock.calls.length).toBe(callsAfterFirst);

    const repoReport = await source.query!([{ kinds: [30078], authors: [repo.pubkey], '#d': ['my-repo'] }]);
    expect(repoReport.events.map((e) => e.event.id)).toEqual([repo.id]);
  });

  it('discovers nostr-event-index roots over non-relay P2P sources in createNostrRuntime with relays: []', async () => {
    const store = new MemoryStore();
    const key = generateSecretKey();
    const indexed = finalizeEvent({
      kind: 1,
      created_at: 1_700_000_030,
      tags: [],
      content: 'p2p-discovered-archive',
    }, key);
    const root = await new NostrEventStore(store).build(null, [indexed]);
    const rootEvent = finalizeEvent({
      kind: HASHTREE_ROOT_KIND,
      created_at: 1_700_000_031,
      tags: [
        ['d', 'nostr-event-index/p2p'],
        ['l', 'hashtree'],
        ['l', 'nostr-event-index'],
        ['hash', toHex(root!.hash)],
        ...(root!.key ? [['key', toHex(root!.key)]] : []),
      ],
      content: '',
    }, key);

    const runtime = createNostrRuntime({
      relays: [],
      indexStore: store,
      additionalIndexAuthors: [rootEvent.pubkey],
      sources: [{
        id: 'fips',
        async query(filters) {
          const wantsRoot = filters.some((f) => f.kinds?.includes(HASHTREE_ROOT_KIND));
          return {
            events: wantsRoot ? [{ event: rootEvent, source: { kind: 'fips-endpoint', id: 'peer-a' }, priority: 100 }] : [],
            complete: true,
          };
        },
        subscribe() {
          return { close() {} };
        },
      }],
    });
    try {
      const result = await runtime.query([{ kinds: [1], authors: [indexed.pubkey] }]);
      expect(result.events.map((e) => e.id)).toEqual([indexed.id]);
    } finally {
      await runtime.close();
    }
  });
});
