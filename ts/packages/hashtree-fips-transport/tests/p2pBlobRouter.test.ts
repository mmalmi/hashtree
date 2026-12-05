import { describe, expect, it, vi } from 'vitest';
import { MemoryStore, sha256, toHex } from '@hashtree/core';
import { P2PBlobRouter } from '../src/p2pBlobRouter.js';

describe('P2PBlobRouter', () => {
  it('queries the hinted peer first before falling back to other peers', async () => {
    const store = new MemoryStore();
    const bytes = new Uint8Array([1, 2, 3, 4, 5]);
    const hash = await sha256(bytes);
    const hashHex = toHex(hash);
    const order: string[] = [];

    const router = new P2PBlobRouter({
      localStore: store,
      getConnectedPeerIds: () => ['peer-a', 'peer-b', 'peer-c'],
      fetchFromPeer: async (_hex, peerId, htl) => {
        order.push(`${peerId}:${htl}`);
        return peerId === 'peer-c' ? bytes : null;
      },
    });

    router.observePeerHint('peer-c');
    const result = await router.fetch(hashHex);
    expect(result).toEqual(bytes);
    expect(order).toEqual(['peer-c:4']);
    router.close();
  });

  it('serves hot blocks from RAM LRU cache without repeated store reads', async () => {
    const store = new MemoryStore();
    const bytes = new Uint8Array([9, 8, 7, 6]);
    const hash = await sha256(bytes);
    const hashHex = toHex(hash);
    const getSpy = vi.spyOn(store, 'get');

    const router = new P2PBlobRouter({
      localStore: store,
      getConnectedPeerIds: () => ['peer-a'],
      fetchFromPeer: async () => bytes,
    });

    expect(await router.fetch(hashHex)).toEqual(bytes);
    getSpy.mockClear();

    const served = await router.serveBlob(hash, 'peer-b', new AbortController().signal, 0);
    expect(served).toEqual(bytes);
    expect(getSpy).not.toHaveBeenCalled();
    router.close();
  });

  it('never deadlocks when two peers forward the same missing hash to each other', async () => {
    const hash = await sha256(new Uint8Array([42, 43, 44]));
    const hashHex = toHex(hash);
    const storeA = new MemoryStore();
    const storeB = new MemoryStore();

    const routerA = new P2PBlobRouter({
      localStore: storeA,
      getConnectedPeerIds: () => ['peer-b'],
      fetchFromPeer: async (_hex, _peerId, htl, signal) => (
        routerB.serveBlob(hash, 'peer-a', signal ?? new AbortController().signal, htl)
      ),
    });

    const routerB = new P2PBlobRouter({
      localStore: storeB,
      getConnectedPeerIds: () => ['peer-a'],
      fetchFromPeer: async (_hex, _peerId, htl, signal) => (
        routerA.serveBlob(hash, 'peer-b', signal ?? new AbortController().signal, htl)
      ),
    });

    const [a, b] = await Promise.all([routerA.fetch(hashHex), routerB.fetch(hashHex)]);
    expect(a).toBeNull();
    expect(b).toBeNull();
    routerA.close();
    routerB.close();
  });

  it('honors HTL 0 as local-only on inbound serveBlob', async () => {
    const store = new MemoryStore();
    const hash = await sha256(new Uint8Array([7, 7, 7]));
    const fetchFromPeer = vi.fn(async () => new Uint8Array([7, 7, 7]));

    const router = new P2PBlobRouter({
      localStore: store,
      getConnectedPeerIds: () => ['peer-b'],
      fetchFromPeer,
    });

    const served = await router.serveBlob(hash, 'peer-a', new AbortController().signal, 0);
    expect(served).toBeNull();
    expect(fetchFromPeer).not.toHaveBeenCalled();
    router.close();
  });

  it('aborts slower sibling peers when a hedged peer replies and forwards caller abort', async () => {
    const store = new MemoryStore();
    const bytes = new Uint8Array([11, 22, 33]);
    const hash = await sha256(bytes);
    const hashHex = toHex(hash);
    const peerSignals = new Map<string, AbortSignal | undefined>();

    const router = new P2PBlobRouter({
      localStore: store,
      getConnectedPeerIds: () => ['peer-1', 'peer-2'],
      fetchFromPeer: async (_hex, peerId, _htl, signal) => {
        peerSignals.set(peerId, signal);
        if (peerSignals.size === 1) {
          return new Promise((resolve) => {
            signal?.addEventListener('abort', () => resolve(null), { once: true });
          });
        }
        return bytes;
      },
    });
    const winner = await router.fetch(hashHex);
    expect(winner).toEqual(bytes);
    const [firstPeer] = [...peerSignals.keys()];
    expect(peerSignals.get(firstPeer!)?.aborted).toBe(true);

    const missingHash = toHex(await sha256(new Uint8Array([99])));
    let cancelledSignal: AbortSignal | undefined;
    const router2 = new P2PBlobRouter({
      localStore: new MemoryStore(),
      getConnectedPeerIds: () => ['hung-peer'],
      fetchFromPeer: async (_hex, _peerId, _htl, signal) => {
        cancelledSignal = signal;
        return new Promise((resolve) => {
          signal?.addEventListener('abort', () => resolve(null), { once: true });
        });
      },
    });
    const caller = new AbortController();
    const pending = router2.fetch(missingHash, undefined, 4, caller.signal);
    await vi.waitFor(() => expect(cancelledSignal).toBeDefined());
    caller.abort(new Error('caller cancelled'));
    await expect(pending).resolves.toBeNull();
    expect(cancelledSignal?.aborted).toBe(true);
    router.close();
    router2.close();
  });

  it('queues excess inbound forwards instead of returning false misses and respects abort while queued', async () => {
    const store = new MemoryStore();
    const blocks = await Promise.all(
      Array.from({ length: 8 }, async (_, i) => {
        const data = Uint8Array.from({ length: 64 }, (__, j) => (i * 17 + j) & 0xff);
        const hash = await sha256(data);
        return { data, hash, hex: toHex(hash) };
      }),
    );
    const byHex = new Map(blocks.map((b) => [b.hex, b.data]));
    let inFlight = 0;
    let peakInFlight = 0;

    const router = new P2PBlobRouter({
      localStore: store,
      maxForwardConcurrency: 2,
      getConnectedPeerIds: () => ['upstream', 'downstream'],
      fetchFromPeer: async (hex, peerId) => {
        if (peerId !== 'upstream') return null;
        inFlight += 1;
        peakInFlight = Math.max(peakInFlight, inFlight);
        await new Promise((r) => setTimeout(r, 15));
        inFlight -= 1;
        return byHex.get(hex) ?? null;
      },
    });

    try {
      const results = await Promise.all(
        blocks.map((b) => router.serveBlob(b.hash, 'downstream', new AbortController().signal, 3)),
      );
      expect(peakInFlight).toBeLessThanOrEqual(2);
      for (let i = 0; i < blocks.length; i += 1) {
        expect(results[i]).toEqual(blocks[i]!.data);
      }

      // Aborting a queued forward resolves null promptly without leaking slots.
      const extraHash = await sha256(new Uint8Array([200, 201, 202]));
      const abort = new AbortController();
      abort.abort();
      await expect(router.serveBlob(extraHash, 'downstream', abort.signal, 3)).resolves.toBeNull();
    } finally {
      router.close();
    }
  });

  it('demotes a stale hint peer after misses and skips repeated HTL=0 probes for proven forwarders', async () => {
    const store = new MemoryStore();
    const blocks = await Promise.all(
      Array.from({ length: 5 }, async (_, i) => {
        const data = Uint8Array.from([i + 10, i + 20, i + 30]);
        const hash = await sha256(data);
        return { data, hash, hex: toHex(hash) };
      }),
    );
    const byHex = new Map(blocks.map((b) => [b.hex, b.data]));
    const calls: string[] = [];

    const router = new P2PBlobRouter({
      localStore: store,
      getConnectedPeerIds: () => ['decoy', 'relay'],
      fetchFromPeer: async (hex, peerId, htl) => {
        calls.push(`${peerId}:${htl}`);
        // relay only finds the block when forwarding (htl > 0)
        if (peerId === 'relay' && htl > 0) return byHex.get(hex) ?? null;
        return null;
      },
    });

    try {
      router.observePeerHint('decoy');
      for (const b of blocks) {
        await expect(router.fetch(b.hex)).resolves.toEqual(b.data);
      }
      // Decoy should only be probed initially, then demoted once relay proves itself.
      const decoyCalls = calls.filter((c) => c.startsWith('decoy:'));
      expect(decoyCalls.length).toBeLessThanOrEqual(2);
      // After relay proves forwarding works, later fetches skip the HTL=0 probe on relay.
      const relayHtl0Calls = calls.filter((c) => c === 'relay:0');
      expect(relayHtl0Calls.length).toBeLessThanOrEqual(2);
    } finally {
      router.close();
    }
  });
});
