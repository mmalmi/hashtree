import { describe, expect, it, vi } from 'vitest';
import { finalizeEvent, generateSecretKey, getPublicKey } from 'nostr-tools/pure';
import { nip19 } from 'nostr-tools';
import { createNostrRefResolver, type NostrEvent } from '../src/resolver/nostr.js';
import { HASHTREE_ROOT_KIND } from '../src/snapshot.js';

describe('NostrRefResolver unit optimizations', () => {
  it('microtask-batches list() bursts, pre-filters invalid/stale events before signature verification, and unsubscribes on stop()', async () => {
    const sk = generateSecretKey();
    const pk = getPublicKey(sk);
    const npub = nip19.npubEncode(pk);

    let emitEvent!: (event: NostrEvent) => void;
    const listUnsubscribe = vi.fn();
    const resolver = createNostrRefResolver({
      subscribe: (_filter, onEvent) => {
        emitEvent = onEvent;
        return listUnsubscribe;
      },
      publish: async () => true,
      getPubkey: () => pk,
      nip19,
    });

    const emissions: number[] = [];
    resolver.list!(npub, (entries) => {
      emissions.push(entries.length);
    });

    const valid1 = finalizeEvent({
      kind: HASHTREE_ROOT_KIND,
      created_at: 1_700_000_200,
      tags: [['d', 'tree-a'], ['l', 'hashtree'], ['hash', '11'.repeat(32)]],
      content: '',
    }, sk);
    const valid2 = finalizeEvent({
      kind: HASHTREE_ROOT_KIND,
      created_at: 1_700_000_201,
      tags: [['d', 'tree-b'], ['l', 'hashtree'], ['hash', '22'.repeat(32)]],
      content: '',
    }, sk);
    const invalidSig: NostrEvent = {
      ...valid1,
      id: 'ff'.repeat(32),
      created_at: 1_700_000_300,
      tags: [['d', 'tree-a'], ['l', 'hashtree'], ['hash', '33'.repeat(32)]],
      sig: '00'.repeat(64),
    };
    const wrongLabel: NostrEvent = {
      ...valid1,
      tags: [['d', 'tree-c'], ['l', 'other'], ['hash', '44'.repeat(32)]],
    };

    // Burst synchronously: valid1, duplicate valid1, valid2, wrong-label, invalid-sig
    emitEvent(valid1);
    emitEvent(valid1);
    emitEvent(valid2);
    emitEvent(wrongLabel);
    emitEvent(invalidSig);

    // Before microtask flush, no relay callback has fired yet
    expect(emissions).toEqual([]);
    await Promise.resolve();
    // All burst updates coalesced into 1 callback emission with the 2 valid trees
    expect(emissions).toEqual([2]);

    resolver.stop?.();
    expect(listUnsubscribe).toHaveBeenCalledTimes(1);
  });
});
