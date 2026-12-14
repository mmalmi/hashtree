import { describe, expect, it } from 'vitest';
import { MemoryStore } from '@hashtree/core';
import { finalizeEvent, generateSecretKey } from 'nostr-tools/pure';
import { NostrEventStore } from '../src/events.js';

describe('parameterized replaceable query planning', () => {
  it('resolves kind 30078 author+d-tag queries via parameterized_replaceable point lookup', async () => {
    const store = new MemoryStore();
    const events = new NostrEventStore(store);
    const skA = generateSecretKey();
    const skB = generateSecretKey();

    const oldRepo = finalizeEvent({
      kind: 30078,
      created_at: 1_700_000_001,
      tags: [['d', 'demo-repo'], ['l', 'hashtree']],
      content: 'v1',
    }, skA);
    const newRepo = finalizeEvent({
      kind: 30078,
      created_at: 1_700_000_002,
      tags: [['d', 'demo-repo'], ['l', 'hashtree']],
      content: 'v2',
    }, skA);
    const otherAuthor = finalizeEvent({
      kind: 30078,
      created_at: 1_700_000_003,
      tags: [['d', 'demo-repo'], ['l', 'hashtree']],
      content: 'other',
    }, skB);

    const root = await events.build(null, [oldRepo, newRepo, otherAuthor]);
    expect(root).not.toBeNull();

    const hits = await events.query(root, {
      kinds: [30078],
      authors: [newRepo.pubkey],
      tags: { d: ['demo-repo'] },
    });
    expect(hits.map((e) => e.id)).toEqual([newRepo.id]);
    expect(hits[0]?.content).toBe('v2');
  });
});
