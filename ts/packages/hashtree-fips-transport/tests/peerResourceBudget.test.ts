import { describe, expect, it } from 'vitest';
import { MemoryStore, sha256, toHex } from '@hashtree/core';
import type { FipsDatagramEndpoint, FipsServiceContext } from '@fips/tcp';
import { P2PBlobRouter } from '../src/p2pBlobRouter.js';
import { PeerResourceBudget } from '../src/peerResourceBudget.js';
import { TcpBlobTransport } from '../src/tcpBlobTransport.js';

function createDirectBus() {
  const handlers = new Map<string, (ctx: FipsServiceContext) => Promise<void> | void>();
  return {
    endpoint(peerId: string): FipsDatagramEndpoint {
      return {
        registerService(port, handler) {
          const key = `${peerId}:${port}`;
          handlers.set(key, handler);
          return () => {
            if (handlers.get(key) === handler) handlers.delete(key);
          };
        },
        async sendDatagram({ dst, srcPort, dstPort, payload }) {
          const copy = payload.slice();
          queueMicrotask(() => {
            const handler = handlers.get(`${dst}:${dstPort}`);
            if (handler) {
              void handler({
                src: peerId,
                peerId,
                srcPort: srcPort ?? dstPort,
                dstPort,
                payload: copy,
              });
            }
          });
        },
      };
    },
  };
}

describe('PeerResourceBudget', () => {
  it('bounds baseline strangers while promoting mutually helpful and paying peers', () => {
    let nowMs = 1_000;
    const payingPeers = new Set<string>();
    const budget = new PeerResourceBudget({
      policy: {
        enabled: true,
        baselineUploadBytesPerSecond: 16 * 1024,
        baselineBurstBytes: 32 * 1024,
        baselineMaxConcurrent: 1,
        baselineAllowForwarding: false,
        globalBaselineUploadBytesPerSecond: 16 * 1024,
        helpfulUploadBytesPerSecond: 256 * 1024,
        helpfulBurstBytes: 512 * 1024,
        helpfulMaxConcurrent: 3,
        helpfulAllowForwarding: true,
        helpfulMinReceivedBytes: 32 * 1024,
        reciprocityMultiplier: 2,
        helpfulGraceBytes: 64 * 1024,
        payingUploadBytesPerSecond: 1024 * 1024,
        payingBurstBytes: 2 * 1024 * 1024,
        payingMaxConcurrent: 6,
        payingAllowForwarding: true,
      },
      isPayingPeer: (peer) => payingPeers.has(peer),
      now: () => nowMs,
    });

    const stranger = '02' + '11'.repeat(32);
    const payer = '03' + '22'.repeat(32);
    payingPeers.add('22'.repeat(32));

    // Stranger starts as baseline: 1 concurrent slot, no forwarding, paced after burst.
    const p1 = budget.tryAcquireInbound(stranger);
    expect(p1?.tier).toBe('baseline');
    expect(p1?.allowForwarding).toBe(false);
    expect(budget.tryAcquireInbound(stranger)).toBeNull();
    expect(budget.reserveUpload(stranger, 32 * 1024)).toMatchObject({ allowed: true, tier: 'baseline' });
    expect(budget.reserveUpload(stranger, 16 * 1024)).toMatchObject({ allowed: false, tier: 'baseline' });
    p1?.release();

    // Paying peer bypasses global baseline exhaustion and gets elevated concurrency + forwarding.
    const payerPermits = [];
    for (let i = 0; i < 6; i += 1) {
      const permit = budget.tryAcquireInbound(payer);
      expect(permit?.tier).toBe('paying');
      expect(permit?.allowForwarding).toBe(true);
      payerPermits.push(permit!);
    }
    expect(budget.tryAcquireInbound(payer)).toBeNull();
    expect(budget.reserveUpload(payer, 512 * 1024)).toMatchObject({ allowed: true, tier: 'paying' });
    for (const permit of payerPermits) permit.release();

    // Once stranger delivers verified bytes to us, it promotes to helpful (normalized key).
    budget.recordVerifiedDownload('11'.repeat(32), 64 * 1024);
    expect(budget.classifyPeer(stranger)).toBe('helpful');
    const h1 = budget.tryAcquireInbound(stranger);
    const h2 = budget.tryAcquireInbound(stranger);
    expect(h1?.tier).toBe('helpful');
    expect(h2?.tier).toBe('helpful');
    expect(h1?.allowForwarding).toBe(true);
    expect(budget.reserveUpload(stranger, 128 * 1024)).toMatchObject({ allowed: true, tier: 'helpful' });
    h1?.release();
    h2?.release();

    // The last 64 KiB exhausts the explicit two-for-one grant plus grace. No oversized final request.
    nowMs += 2_000;
    expect(budget.reserveUpload(stranger, 128 * 1024).allowed).toBe(false);
    expect(budget.reserveUpload(stranger, 64 * 1024)).toMatchObject({ allowed: true, tier: 'helpful' });
    expect(budget.classifyPeer(stranger)).toBe('baseline');

    const snap = budget.snapshot();
    expect(snap.enabled).toBe(true);
    expect(snap.payingPeers).toBe(1);
    expect(snap.concurrencyRejected).toBe(2);
    expect(snap.baselineThrottled).toBe(1);
  });

  it('shares one donation and earned balance with opaque transit, including partial writes', () => {
    const budget = new PeerResourceBudget({ policy: true, now: () => 0 });
    const id = 'ab'.repeat(32);
    expect(budget.sharing.reserve(id, 16384).delayMs).toBe(0);
    expect(budget.reserveUpload(id, 1).allowed).toBe(false);
    budget.recordVerifiedDownload(id, 128 * 1024);
    expect(budget.sharing.reserve('02' + id, 65536).delayMs).toBe(0);
    const upload = budget.reserveUpload(id, 65536);
    expect(upload.allowed).toBe(true);
    upload.refund?.(512);
    upload.refund?.(512);
    expect(budget.sharing.balance(id)).toBe(512);
    expect(budget.sharing.reserve(id, 513).delayMs).toBeGreaterThan(0);
    expect(budget.sharing.reserve(id, 512).delayMs).toBe(0);
    expect(budget.classifyPeer(id)).toBe('baseline');
  });

  it('queues parallel inbound permits cleanly and wakes waiting slots in order', async () => {
    const budget = new PeerResourceBudget({
      policy: { enabled: true, baselineMaxConcurrent: 1 },
    });
    const peer = 'aa'.repeat(32);
    const first = await budget.acquireInbound(peer);
    expect(first).not.toBeNull();

    let secondResolved = false;
    const secondPromise = budget.acquireInbound(peer).then((permit) => {
      secondResolved = true;
      return permit;
    });
    await Promise.resolve();
    expect(secondResolved).toBe(false);

    first!.release();
    const second = await secondPromise;
    expect(second).not.toBeNull();
    expect(secondResolved).toBe(true);
    second!.release();
  });

  it('prioritizes paying and helpful peers ahead of baseline peers in P2PBlobRouter forwarding queue', async () => {
    const payingPeer = '33'.repeat(32);
    const helpfulPeer = '44'.repeat(32);
    const baselinePeer = '55'.repeat(32);

    const budget = new PeerResourceBudget({
      policy: {
        enabled: true,
        baselineAllowForwarding: true,
        helpfulMinReceivedBytes: 1024,
      },
      isPayingPeer: (peer) => peer === payingPeer,
    });
    budget.recordVerifiedDownload(helpfulPeer, 4096);

    const gates = new Map<string, () => void>();
    const startedOrder: string[] = [];
    const upstreamPeer = 'ff'.repeat(32);
    const router = new P2PBlobRouter({
      localStore: new MemoryStore(),
      getConnectedPeerIds: () => [upstreamPeer],
      maxForwardConcurrency: 1,
      peerResourceBudget: budget,
      fetchFromPeer: (hashHex) => new Promise((resolve) => {
        startedOrder.push(hashHex);
        gates.set(hashHex, () => resolve(new Uint8Array([1, 2, 3])));
      }),
    });

    const h0 = await sha256(new Uint8Array([10]));
    const hBase = await sha256(new Uint8Array([11]));
    const hHelp = await sha256(new Uint8Array([12]));
    const hPay = await sha256(new Uint8Array([13]));
    const abort = new AbortController();

    // Fill the single forwarding slot.
    const p0 = router.serveBlob(h0, baselinePeer, abort.signal, 2);
    await new Promise((r) => setTimeout(r, 10));
    expect(startedOrder).toEqual([toHex(h0)]);

    // Enqueue baseline first, then helpful, then paying while slot is busy.
    const pBase = router.serveBlob(hBase, baselinePeer, abort.signal, 2);
    const pHelp = router.serveBlob(hHelp, helpfulPeer, abort.signal, 2);
    const pPay = router.serveBlob(hPay, payingPeer, abort.signal, 2);
    await new Promise((r) => setTimeout(r, 10));

    // Release slots one by one: paying must run first, then helpful, then baseline.
    gates.get(toHex(h0))?.();
    await p0;
    await new Promise((r) => setTimeout(r, 10));
    expect(startedOrder[1]).toBe(toHex(hPay));

    gates.get(toHex(hPay))?.();
    await pPay;
    await new Promise((r) => setTimeout(r, 10));
    expect(startedOrder[2]).toBe(toHex(hHelp));

    gates.get(toHex(hHelp))?.();
    await pHelp;
    await new Promise((r) => setTimeout(r, 10));
    expect(startedOrder[3]).toBe(toHex(hBase));

    gates.get(toHex(hBase))?.();
    await pBase;
    router.close();
  });

  it('auto-promotes a peer to helpful after verified v2 download and serves faster than a throttled stranger', async () => {
    const fabric = createDirectBus();
    const serverId = '10'.repeat(32);
    const helpfulId = '20'.repeat(32);
    const strangerId = '30'.repeat(32);
    const serverStore = new MemoryStore();
    const helpfulStore = new MemoryStore();
    const strangerStore = new MemoryStore();

    const helpfulUpload = new Uint8Array(96 * 1024).fill(7);
    const helpfulHash = await sha256(helpfulUpload);
    await helpfulStore.put(helpfulHash, helpfulUpload);

    const targetBlob = new Uint8Array(80 * 1024).fill(9);
    const targetHash = await sha256(targetBlob);
    await serverStore.put(targetHash, targetBlob);

    const server = new TcpBlobTransport({
      endpoint: fabric.endpoint(serverId),
      localStore: serverStore,
      peerResourcePolicy: {
        enabled: true,
        baselineUploadBytesPerSecond: 32 * 1024,
        baselineBurstBytes: 8 * 1024,
        globalBaselineUploadBytesPerSecond: 32 * 1024,
        helpfulUploadBytesPerSecond: 4 * 1024 * 1024,
        helpfulBurstBytes: 4 * 1024 * 1024,
        helpfulMinReceivedBytes: 64 * 1024,
      },
    });
    const helpfulClient = new TcpBlobTransport({
      endpoint: fabric.endpoint(helpfulId),
      localStore: helpfulStore,
    });
    const strangerClient = new TcpBlobTransport({
      endpoint: fabric.endpoint(strangerId),
      localStore: strangerStore,
    });

    try {
      // Server fetches a verified 96 KiB blob from helpfulClient -> promotes helpfulClient to 'helpful'.
      const fetched = await server.get(helpfulHash, [helpfulId], 0);
      expect(fetched).toEqual(helpfulUpload);
      expect(server.peerResourceBudget.classifyPeer(helpfulId)).toBe('helpful');
      expect(server.peerResourceBudget.classifyPeer(strangerId)).toBe('baseline');

      // Helpful peer downloads 80 KiB quickly without baseline throttling.
      const helpfulStart = performance.now();
      const helpfulGot = await helpfulClient.get(targetHash, [serverId], 0);
      const helpfulMs = performance.now() - helpfulStart;
      expect(helpfulGot).toEqual(targetBlob);

      // Stranger downloads the same 80 KiB and is smoothly paced by baseline limit.
      const strangerStart = performance.now();
      const strangerGot = await strangerClient.get(targetHash, [serverId], 0);
      const strangerMs = performance.now() - strangerStart;
      expect(strangerGot).toEqual(targetBlob);
      expect(strangerMs).toBeGreaterThan(helpfulMs + 400);
      expect(server.peerResourceBudget.snapshot().baselineThrottled).toBeGreaterThan(0);
    } finally {
      await Promise.all([server.close(), helpfulClient.close(), strangerClient.close()]);
    }
  });
});
