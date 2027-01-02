import { afterEach, describe, expect, it, vi } from 'vitest';
import {
  BLOB_NO_RESULT,
  MemoryStore,
  StoreBlobRoute,
  blobData,
  sha256,
  type BlobReply,
  type BlobRoute,
  type BlobRouteContext,
  type Hash,
} from '@hashtree/core';
import { BlobRouter, RoutedStore } from '../src/index.js';

const DATA = new Uint8Array([1, 2, 3]);
const HASH = await sha256(DATA) as Hash;

function route(
  id: string,
  read: (context?: BlobRouteContext) => Promise<BlobReply>,
): BlobRoute {
  return { id, read: (_request, context) => read(context) };
}

describe('BlobRouter', () => {
  afterEach(() => vi.useRealTimers());

  it('tries explicit preferences first and passes a bounded route context', async () => {
    const calls: string[] = [];
    let received: BlobRouteContext | undefined;
    const router = new BlobRouter([
      route('other', async () => {
        calls.push('other');
        return BLOB_NO_RESULT;
      }),
      route('preferred', async (context) => {
        calls.push('preferred');
        received = context;
        return blobData(DATA);
      }),
    ], { requestTimeoutMs: 1_000, routeAttemptBudget: 3 });

    await expect(router.get(HASH, ['preferred'])).resolves.toEqual(DATA);
    expect(calls).toEqual(['preferred']);
    expect(received?.attemptBudget).toBe(3);
    expect(received?.deadlineMs).toBeGreaterThan(Date.now());
  });

  it('keeps misses and failures route-local while the first valid data wins', async () => {
    const router = new BlobRouter([
      route('miss', async () => BLOB_NO_RESULT),
      route('failed', async () => { throw new Error('unreachable'); }),
      route('corrupt', async () => blobData(new Uint8Array([9]))),
      route('valid', async () => blobData(DATA)),
    ], { hedgeDelayMs: 0, maxInFlight: 2 });

    await expect(router.get(HASH)).resolves.toEqual(DATA);
    const outcomes = router.outcomes();
    expect(outcomes.failed?.failureWeight).toBeGreaterThan(0);
    expect(outcomes.corrupt?.failureWeight).toBeGreaterThan(0);
    expect(outcomes.valid?.successfulWeight).toBeGreaterThan(0);
  });

  it('returns null only when every attempted route explicitly misses', async () => {
    const allMiss = new BlobRouter([
      route('one', async () => BLOB_NO_RESULT),
      route('two', async () => BLOB_NO_RESULT),
    ], { hedgeDelayMs: 0 });
    await expect(allMiss.get(HASH)).resolves.toBeNull();

    const uncertain = new BlobRouter([
      route('miss', async () => BLOB_NO_RESULT),
      route('failed', async () => { throw new Error('offline'); }),
    ], { hedgeDelayMs: 0 });
    await expect(uncertain.get(HASH)).rejects.toThrow(/offline/);
  });

  it('bounds hanging routes, aborts them, and continues to another route', async () => {
    vi.useFakeTimers();
    let aborted = false;
    const router = new BlobRouter([
      route('hanging', (context) => new Promise<BlobReply>(() => {
        context?.signal.addEventListener('abort', () => { aborted = true; }, { once: true });
      })),
      route('valid', async () => blobData(DATA)),
    ], { requestTimeoutMs: 100, hedgeDelayMs: 25, maxInFlight: 2 });

    const pending = router.get(HASH, ['hanging']);
    await vi.advanceTimersByTimeAsync(25);
    await expect(pending).resolves.toEqual(DATA);
    expect(aborted).toBe(true);
  });

  it('honors an already-cancelled parent context without launching a route', async () => {
    const calls: string[] = [];
    const controller = new AbortController();
    controller.abort();
    const router = new BlobRouter([
      route('unused', async () => {
        calls.push('unused');
        return blobData(DATA);
      }),
    ]);

    await expect(router.getDetailed(HASH, {
      context: {
        signal: controller.signal,
        deadlineMs: Date.now() + 1_000,
        attemptBudget: 1,
      },
    })).rejects.toThrow(/cancelled/);
    expect(calls).toEqual([]);
  });

  it('cancels an active search without spending more route budget', async () => {
    const calls: string[] = [];
    const controller = new AbortController();
    let started: (() => void) | undefined;
    const routeStarted = new Promise<void>((resolve) => { started = resolve; });
    const router = new BlobRouter([
      route('hanging', (context) => new Promise<BlobReply>(() => {
        calls.push('hanging');
        context?.signal.addEventListener('abort', () => calls.push('aborted'), { once: true });
        started?.();
      })),
      route('unused', async () => {
        calls.push('unused');
        return blobData(DATA);
      }),
    ], { hedgeDelayMs: 1_000 });

    const pending = router.getDetailed(HASH, {
      context: {
        signal: controller.signal,
        deadlineMs: Date.now() + 2_000,
        attemptBudget: 2,
      },
    });
    await routeStarted;
    controller.abort();

    await expect(pending).rejects.toThrow(/cancelled/);
    expect(calls).toEqual(['hanging', 'aborted']);
    expect(router.outcomes().hanging?.failureWeight).toBe(0);
  });

  it('caches only centrally verified data in the explicitly selected cache', async () => {
    const cache = new MemoryStore();
    const router = new BlobRouter([
      route('source', async () => blobData(DATA)),
    ], { cache });

    await expect(router.get(HASH)).resolves.toEqual(DATA);
    await expect(cache.get(HASH)).resolves.toEqual(DATA);
  });

  it('can itself be used as one opaque composite route', async () => {
    const inner = new BlobRouter([
      route('peer-a', async () => BLOB_NO_RESULT),
      route('peer-b', async () => blobData(DATA)),
    ], { id: 'providers', hedgeDelayMs: 0 });

    await expect(inner.read(
      { hash: HASH, htl: 10 },
      { signal: new AbortController().signal, deadlineMs: Date.now() + 1_000, attemptBudget: 2 },
    )).resolves.toEqual(blobData(DATA));
  });

  it('hard-filters routes independently from preference ordering', async () => {
    const calls: string[] = [];
    const router = new BlobRouter([
      route('local', async () => {
        calls.push('local');
        return blobData(DATA);
      }),
      { ...route('remote-a', async () => {
        calls.push('remote-a');
        return BLOB_NO_RESULT;
      }), groupId: 'remote' },
      { ...route('remote-b', async () => {
        calls.push('remote-b');
        return blobData(DATA);
      }), groupId: 'remote' },
    ], { hedgeDelayMs: 0 });

    await expect(router.getDetailed(HASH, { allowedRouteIds: ['remote'] }))
      .resolves.toEqual({ data: DATA, routeId: 'remote-b' });
    expect(calls).toEqual(['remote-a', 'remote-b']);
  });

  it('adapts toward a lower-latency reliable route', async () => {
    const calls: string[] = [];
    const delayed = (id: string, delayMs: number) => route(id, () => new Promise((resolve) => {
      calls.push(id);
      setTimeout(() => resolve(blobData(DATA)), delayMs);
    }));
    const router = new BlobRouter([
      delayed('slow', 20),
      delayed('fast', 2),
    ], { hedgeDelayMs: 100 });

    await router.get(HASH, ['slow']);
    await router.get(HASH, ['fast']);
    calls.length = 0;
    await router.get(HASH);
    expect(calls).toEqual(['fast']);
  });

  it('bounds route attempts and resets learned cooldown when a route object is replaced', async () => {
    const failed = route('provider', async () => { throw new Error('offline'); });
    const fallback = route('fallback', async () => blobData(DATA));
    const router = new BlobRouter([failed, fallback], {
      hedgeDelayMs: 0,
      maxRouteAttempts: 1,
      initialCooldownMs: 10_000,
    });

    await expect(router.get(HASH, ['provider'])).rejects.toThrow(/attempt budget/);
    expect(router.outcomes().provider?.coolingDown).toBe(true);

    const replacement = route('provider', async () => blobData(DATA));
    router.setRoutes([replacement, fallback]);
    expect(router.outcomes().provider?.coolingDown).toBe(false);
    await expect(router.get(HASH, ['provider'])).resolves.toEqual(DATA);
  });

  it('cools down a hanging route beaten by a hedged sibling and aborts it', async () => {
    let hangingCalls = 0;
    let hangingAborted = 0;
    const hanging = route('blossom', (ctx) => new Promise((_resolve, reject) => {
      hangingCalls += 1;
      const onAbort = () => {
        hangingAborted += 1;
        reject(ctx?.signal?.reason ?? new Error('aborted'));
      };
      if (ctx?.signal?.aborted) {
        onAbort();
        return;
      }
      ctx?.signal?.addEventListener('abort', onAbort, { once: true });
    }));
    const healthy = route('p2p', async () => blobData(DATA));
    const router = new BlobRouter([hanging, healthy], {
      hedgeDelayMs: 25,
      initialCooldownMs: 5_000,
      maxCooldownMs: 30_000,
    });

    await expect(router.get(HASH)).resolves.toEqual(DATA);
    expect(hangingCalls).toBe(1);
    expect(hangingAborted).toBe(1);
    expect(router.outcomes().blossom?.coolingDown).toBe(true);
    expect((router.outcomes().blossom?.timeoutWeight ?? 0)).toBeGreaterThan(0);

    // Next 20 reads (crossing the 16th explore interval) must stay on healthy p2p while blossom cools down.
    for (let i = 0; i < 20; i += 1) {
      await expect(router.get(HASH)).resolves.toEqual(DATA);
    }
    expect(hangingCalls).toBe(1);
  });

  it('does not busy-spin timers once maxInFlight routes are active', async () => {
    vi.useFakeTimers();
    const timeoutSpy = vi.spyOn(globalThis, 'setTimeout');
    try {
      const slow = (id: string, ms: number) => route(id, () => new Promise<BlobReply>((resolve) => {
        setTimeout(() => resolve(blobData(DATA)), ms);
      }));
      const router = new BlobRouter([slow('r1', 200), slow('r2', 200)], {
        hedgeDelayMs: 10,
        maxInFlight: 2,
        requestTimeoutMs: 1_000,
      });

      const pending = router.get(HASH);
      await vi.advanceTimersByTimeAsync(200);
      await expect(pending).resolves.toEqual(DATA);

      // 2 route timers + 2 router wait timers (hedge + deadline), no setTimeout(0) spin!
      expect(timeoutSpy.mock.calls.length).toBeLessThanOrEqual(4);
    } finally {
      timeoutSpy.mockRestore();
    }
  });

  it('skips redundant cache.put writebacks when the winning route is backed by the same cache store', async () => {
    const backing = new MemoryStore();
    await backing.put(HASH, DATA);
    const putSpy = vi.spyOn(backing, 'put');
    const router = new BlobRouter([
      new StoreBlobRoute('idb', backing),
      route('remote', async () => blobData(DATA)),
    ], { cache: backing });

    await expect(router.getDetailed(HASH, { preferredRouteIds: ['idb'] }))
      .resolves.toEqual({ data: DATA, routeId: 'idb' });
    expect(putSpy).not.toHaveBeenCalled();

    // Wins from a different route still populate the cache.
    await expect(router.getDetailed(HASH, { allowedRouteIds: ['remote'] }))
      .resolves.toEqual({ data: DATA, routeId: 'remote' });
    expect(putSpy).toHaveBeenCalledTimes(1);
  });

  it('tracks misses and prefers reliable routes over repeatedly missing routes', async () => {
    const calls: string[] = [];
    const router = new BlobRouter([
      route('always-miss', async () => {
        calls.push('always-miss');
        return BLOB_NO_RESULT;
      }),
      route('reliable', async () => {
        calls.push('reliable');
        return blobData(DATA);
      }),
    ], { hedgeDelayMs: 100 });

    // First read probes always-miss (registration order), misses, then hits reliable.
    await expect(router.get(HASH)).resolves.toEqual(DATA);
    expect(calls).toEqual(['always-miss', 'reliable']);
    expect(router.outcomes()['always-miss']?.missWeight).toBeGreaterThan(0);

    // Next reads prefer reliable directly without probing always-miss first.
    calls.length = 0;
    await expect(router.get(HASH)).resolves.toEqual(DATA);
    expect(calls).toEqual(['reliable']);
  });

  it('adapts hedge delay to observed route RTT (avoids premature hedging on high-RTT routes)', async () => {
    vi.useFakeTimers();
    const calls: string[] = [];
    let primaryDelay = 200;
    const router = new BlobRouter([
      route('high-rtt', () => new Promise<BlobReply>((resolve) => {
        calls.push('high-rtt');
        setTimeout(() => resolve(blobData(DATA)), primaryDelay);
      })),
      route('backup', () => new Promise<BlobReply>((resolve) => {
        calls.push('backup');
        setTimeout(() => resolve(blobData(DATA)), 250);
      })),
    ], { hedgeDelayMs: 75, maxInFlight: 2, requestTimeoutMs: 5_000 });

    // Warm high-rtt directly so the router learns ~200ms RTT.
    for (let i = 0; i < 3; i += 1) {
      const p = router.getDetailed(HASH, { allowedRouteIds: ['high-rtt'] });
      await vi.advanceTimersByTimeAsync(200);
      await expect(p).resolves.toEqual({ data: DATA, routeId: 'high-rtt' });
    }
    // Warm backup at 250ms so both have observations and high-rtt wins ranking.
    const warmBackup = router.getDetailed(HASH, { allowedRouteIds: ['backup'] });
    await vi.advanceTimersByTimeAsync(250);
    await expect(warmBackup).resolves.toEqual({ data: DATA, routeId: 'backup' });

    // Now on a normal 200ms read, adaptive hedging waits past 75ms (tail guard > 200ms) so backup is NOT wasted!
    calls.length = 0;
    const normal = router.getDetailed(HASH);
    await vi.advanceTimersByTimeAsync(200);
    await expect(normal).resolves.toEqual({ data: DATA, routeId: 'high-rtt' });
    expect(calls).toEqual(['high-rtt']);

    // When primary stalls past its adaptive tail guard (~296ms), backup hedges in cleanly.
    calls.length = 0;
    primaryDelay = 4_000;
    const stalled = router.getDetailed(HASH);
    await vi.advanceTimersByTimeAsync(600);
    await expect(stalled).resolves.toEqual({ data: DATA, routeId: 'backup' });
    expect(calls).toEqual(['high-rtt', 'backup']);
  });

  it('learns linear RTT + bandwidth per route to pick low-RTT peers for small blobs and high-BW CDNs for large blobs', async () => {
    vi.useFakeTimers();
    const smallData = new Uint8Array(4 * 1024).fill(7);
    const smallHash = await sha256(smallData) as Hash;
    const largeData = new Uint8Array(1024 * 1024).fill(9);
    const largeHash = await sha256(largeData) as Hash;

    const calls: string[] = [];
    const makeSizedRoute = (id: string, rttMs: number, msPerMib: number): BlobRoute => ({
      id,
      read: (req) => new Promise<BlobReply>((resolve) => {
        calls.push(id);
        const isLarge = req.hash === largeHash;
        const payload = isLarge ? largeData : smallData;
        const delay = rttMs + (isLarge ? msPerMib : 0);
        setTimeout(() => resolve(blobData(payload)), delay);
      }),
    });

    const router = new BlobRouter([
      makeSizedRoute('p2p-capped', 10, 2_000),
      makeSizedRoute('cdn-fast', 60, 50),
    ], { hedgeDelayMs: 500, maxInFlight: 2, requestTimeoutMs: 10_000 });

    // Train both routes on small and large blobs.
    for (const id of ['p2p-capped', 'cdn-fast']) {
      const pSmall = router.getDetailed(smallHash, { allowedRouteIds: [id], expectedBytes: smallData.byteLength });
      await vi.advanceTimersByTimeAsync(100);
      await pSmall;

      const pLarge = router.getDetailed(largeHash, { allowedRouteIds: [id], expectedBytes: largeData.byteLength });
      await vi.advanceTimersByTimeAsync(2_500);
      await pLarge;
    }

    const snap = router.outcomes(largeData.byteLength);
    expect((snap['p2p-capped']?.msPerMib ?? 0)).toBeGreaterThan((snap['cdn-fast']?.msPerMib ?? 0) * 5);

    // Small blob should pick low-RTT p2p-capped first.
    calls.length = 0;
    const smallRes = router.getDetailed(smallHash, { expectedBytes: smallData.byteLength });
    await vi.advanceTimersByTimeAsync(50);
    await expect(smallRes).resolves.toEqual({ data: smallData, routeId: 'p2p-capped' });
    expect(calls).toEqual(['p2p-capped']);

    // Large 1 MiB blob should pick high-bandwidth cdn-fast first.
    calls.length = 0;
    const largeRes = router.getDetailed(largeHash, { expectedBytes: largeData.byteLength });
    await vi.advanceTimersByTimeAsync(200);
    await expect(largeRes).resolves.toEqual({ data: largeData, routeId: 'cdn-fast' });
    expect(calls).toEqual(['cdn-fast']);
  });

  it('strictly waits for lower-tier routes to finish before launching higher-tier fallback routes', async () => {
    vi.useFakeTimers();
    const events: string[] = [];
    const tier0SlowMiss: BlobRoute = {
      id: 'tier0-miss',
      tier: 0,
      read: () => new Promise<BlobReply>((resolve) => {
        events.push('tier0-start');
        setTimeout(() => {
          events.push('tier0-end');
          resolve(BLOB_NO_RESULT);
        }, 40);
      }),
    };
    const tier1Fallback: BlobRoute = {
      id: 'tier1-fallback',
      tier: 1,
      read: async () => {
        events.push('tier1-start');
        return blobData(DATA);
      },
    };

    const router = new BlobRouter([tier1Fallback, tier0SlowMiss], {
      hedgeDelayMs: 0,
      maxInFlight: 4,
      requestTimeoutMs: 1_000,
    });

    // Even when tier1 is listed first and preferred, tier0 must finish first.
    const pending = router.getDetailed(HASH, { preferredRouteIds: ['tier1-fallback'] });
    await vi.advanceTimersByTimeAsync(50);
    await expect(pending).resolves.toEqual({ data: DATA, routeId: 'tier1-fallback' });
    expect(events).toEqual(['tier0-start', 'tier0-end', 'tier1-start']);
  });

  it('deduplicates streaming onChunk progress across hedged routes and enforces maxBytes', async () => {
    vi.useFakeTimers();
    const payload = new Uint8Array([1, 2, 3, 4, 5, 6, 7, 8]);
    const payloadHash = await sha256(payload) as Hash;

    const slowStreamer: BlobRoute = {
      id: 'slow',
      read: (_req, ctx) => new Promise<BlobReply>((resolve) => {
        setTimeout(() => ctx?.onChunk?.(4), 10);
        setTimeout(() => resolve(blobData(payload)), 200);
      }),
    };
    const fastStreamer: BlobRoute = {
      id: 'fast',
      read: (_req, ctx) => new Promise<BlobReply>((resolve) => {
        setTimeout(() => ctx?.onChunk?.(3), 5);
        setTimeout(() => ctx?.onChunk?.(5), 15);
        setTimeout(() => resolve(blobData(payload)), 20);
      }),
    };

    const router = new BlobRouter([slowStreamer, fastStreamer], {
      hedgeDelayMs: 25,
      maxInFlight: 2,
      requestTimeoutMs: 1_000,
    });

    const deltas: number[] = [];
    const pending = router.getDetailed(payloadHash, {
      maxBytes: 8,
      onChunk: (n) => deltas.push(n),
    });
    await vi.advanceTimersByTimeAsync(100);
    await expect(pending).resolves.toEqual({ data: payload, routeId: 'fast' });
    // slow reports 4 -> fast reports 3 (ignored, <=4), then +5 (total 8 -> advance +4). Sum is exact payload length!
    expect(deltas.reduce((a, b) => a + b, 0)).toBe(8);

    // maxBytes violation rejects corrupt/oversized route.
    const oversized = router.getDetailed(payloadHash, { maxBytes: 4 });
    const rejected = expect(oversized).rejects.toThrow(/exceed/i);
    await vi.advanceTimersByTimeAsync(500);
    await rejected;
  });

  it('honors explicit explorationInterval on non-cooling-down routes while skipping cooling-down routes', async () => {
    const calls: string[] = [];
    const router = new BlobRouter([
      route('fast', async () => { calls.push('fast'); return blobData(DATA); }),
      route('slower', () => new Promise<BlobReply>((resolve) => {
        calls.push('slower');
        setTimeout(() => resolve(blobData(DATA)), 15);
      })),
      route('broken', async () => {
        calls.push('broken');
        throw new Error('down');
      }),
    ], {
      explorationInterval: 5,
      hedgeDelayMs: 100,
      initialCooldownMs: 10_000,
    });

    await router.get(HASH, ['fast']);
    await router.get(HASH, ['slower']);
    await expect(router.getDetailed(HASH, { allowedRouteIds: ['broken'] })).rejects.toThrow(/down/);
    // Search #4 runs normally and picks 'fast', making 'slower' the stalest non-cooling-down route.
    calls.length = 0;
    await expect(router.get(HASH)).resolves.toEqual(DATA);
    expect(calls).toEqual(['fast']);
    // Search #5 hits explorationInterval=5 -> promotes 'slower' (oldest non-cooling-down), skips 'broken'!
    calls.length = 0;
    await expect(router.get(HASH)).resolves.toEqual(DATA);
    expect(calls).toEqual(['slower']);
  });
});

describe('RoutedStore', () => {
  it('serves primary hits directly, coalesces concurrent remote reads, isolates copies, and aborts only when all callers leave', async () => {
    const primary = new MemoryStore();
    let routeCalls = 0;
    let aborts = 0;
    let release!: () => void;
    const gate = new Promise<void>((resolve) => { release = resolve; });

    const router = new BlobRouter([
      route('remote', async (context) => {
        routeCalls += 1;
        context?.signal.addEventListener('abort', () => { aborts += 1; });
        await gate;
        context?.onChunk?.(DATA.byteLength);
        return blobData(DATA);
      }),
    ], { hedgeDelayMs: 0 });

    const store = new RoutedStore({ primary, router });
    const leaveEarly = new AbortController();
    let heard = 0;

    const p1 = store.read(HASH, { signal: new AbortController().signal });
    const p2 = store.read(HASH, { signal: leaveEarly.signal });
    const p3 = store.read(HASH, {
      signal: new AbortController().signal,
      onChunk: (n) => { heard += n; },
    });

    await new Promise((r) => setTimeout(r, 10));
    leaveEarly.abort(new DOMException('left', 'AbortError'));
    await expect(p2).rejects.toMatchObject({ name: 'AbortError' });
    expect(aborts).toBe(0);

    release();
    const [a, c] = await Promise.all([p1, p3]);
    expect(routeCalls).toBe(1);
    expect(heard).toBe(DATA.byteLength);
    expect(a).toEqual(DATA);
    expect(c).toEqual(DATA);
    // Shared callers receive independent buffers.
    a!.fill(0);
    expect(c).toEqual(DATA);

    // Subsequent read hits primary cache without touching router.
    await new Promise((r) => setTimeout(r, 10));
    const cached = await store.get(HASH);
    expect(cached).toEqual(DATA);
    expect(routeCalls).toBe(1);

    // Aborting the sole reader aborts the underlying route fetch.
    const otherData = new Uint8Array([4, 5, 6, 7]);
    const otherHash = await sha256(otherData) as Hash;
    const hangRouter = new BlobRouter([
      route('hang', (context) => new Promise((_resolve, reject) => {
        context?.signal.addEventListener('abort', () => {
          aborts += 1;
          reject(context.signal.reason);
        });
      })),
    ], { hedgeDelayMs: 0 });
    const hangStore = new RoutedStore({ primary: new MemoryStore(), router: hangRouter });
    const sole = new AbortController();
    const hanging = hangStore.read(otherHash, { signal: sole.signal });
    await new Promise((r) => setTimeout(r, 10));
    sole.abort(new DOMException('cancelled', 'AbortError'));
    await expect(hanging).rejects.toMatchObject({ name: 'AbortError' });
    expect(aborts).toBe(1);
  });
});
