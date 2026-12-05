import { describe, expect, it, vi, afterEach } from 'vitest';
import { FallbackStore } from '../src/store/fallback.js';
import { sha256 } from '../src/hash.js';
import type { Store } from '../src/types.js';

function makePrimary(): Store {
  return {
    put: vi.fn().mockResolvedValue(true),
    get: vi.fn().mockResolvedValue(null),
    has: vi.fn().mockResolvedValue(false),
    delete: vi.fn().mockResolvedValue(false),
  };
}

describe('FallbackStore', () => {
  afterEach(() => {
    vi.useRealTimers();
  });

  it('returns the first successful fallback instead of waiting in fallback order', async () => {
    const hash = await sha256(new Uint8Array([2]));
    vi.useFakeTimers();

    const primary = makePrimary();
    const slow = {
      get: vi.fn().mockImplementation(
        () => new Promise<Uint8Array | null>((resolve) => setTimeout(() => resolve(new Uint8Array([2])), 200))
      ),
    };
    const fast = {
      get: vi.fn().mockImplementation(
        () => new Promise<Uint8Array | null>((resolve) => setTimeout(() => resolve(new Uint8Array([2])), 50))
      ),
    };

    const store = new FallbackStore({
      primary,
      fallbacks: [slow, fast],
      timeout: 500,
    });

    const readPromise = store.get(hash);
    await vi.advanceTimersByTimeAsync(50);

    await expect(readPromise).resolves.toEqual(new Uint8Array([2]));
    expect(primary.put).toHaveBeenCalledWith(hash, new Uint8Array([2]));
  });

  it('still caches late fallback data after the initial timeout result', async () => {
    const hash = await sha256(new Uint8Array([9]));
    vi.useFakeTimers();

    const primary = makePrimary();
    const slow = {
      get: vi.fn().mockImplementation(
        () => new Promise<Uint8Array | null>((resolve) => setTimeout(() => resolve(new Uint8Array([9])), 120))
      ),
    };
    const miss = {
      get: vi.fn().mockResolvedValue(null),
    };

    const store = new FallbackStore({
      primary,
      fallbacks: [slow, miss],
      timeout: 50,
    });

    const readPromise = store.get(hash);
    await vi.advanceTimersByTimeAsync(55);
    await expect(readPromise).resolves.toBeNull();

    await vi.advanceTimersByTimeAsync(100);
    await vi.runAllTicks();

    await vi.waitFor(() => {
      expect(primary.put).toHaveBeenCalledWith(hash, new Uint8Array([9]));
    });
  });

  it('coalesces concurrent fallback reads for the same hash', async () => {
    const hash = await sha256(new Uint8Array([7]));
    vi.useFakeTimers();

    const primary = makePrimary();
    const fallback = {
      get: vi.fn().mockImplementation(
        () => new Promise<Uint8Array | null>((resolve) => setTimeout(() => resolve(new Uint8Array([7])), 50))
      ),
    };

    const store = new FallbackStore({
      primary,
      fallbacks: [fallback],
      timeout: 500,
    });

    const first = store.get(hash);
    const second = store.get(hash);

    await vi.advanceTimersByTimeAsync(50);

    await expect(first).resolves.toEqual(new Uint8Array([7]));
    await expect(second).resolves.toEqual(new Uint8Array([7]));
    expect(fallback.get).toHaveBeenCalledTimes(1);
    expect(primary.put).toHaveBeenCalledTimes(1);
    expect(primary.put).toHaveBeenCalledWith(hash, new Uint8Array([7]));
  });

  it('clears timers, aborts losing fallbacks, and avoids redundant primary writes on fast win', async () => {
    const payload = new Uint8Array([4, 5, 6]);
    const hash = await sha256(payload);
    vi.useFakeTimers();

    const primary = makePrimary();
    let slowAborted = false;
    const slow = {
      get: vi.fn((_h: Uint8Array, signal?: AbortSignal) => new Promise<Uint8Array | null>((resolve) => {
        const id = setTimeout(() => resolve(payload), 200);
        signal?.addEventListener('abort', () => {
          slowAborted = true;
          clearTimeout(id);
          resolve(null);
        }, { once: true });
      })),
    };
    const fast = {
      get: vi.fn().mockResolvedValue(payload),
    };

    const store = new FallbackStore({
      primary,
      fallbacks: [slow, fast],
      timeout: 5_000,
    });

    await expect(store.get(hash)).resolves.toEqual(payload);
    expect(slowAborted).toBe(true);
    expect(vi.getTimerCount()).toBe(0);
    expect(primary.put).toHaveBeenCalledTimes(1);
  });

  it('isolates returned buffers between coalesced waiters and forwards watch when supported', async () => {
    const payload = new Uint8Array([1, 2, 3]);
    const hash = await sha256(payload);
    let deliver!: (data: Uint8Array) => void;
    const primary = {
      ...makePrimary(),
      watch: vi.fn((_h: Uint8Array, cb: (d: Uint8Array) => void) => {
        cb(payload);
        return () => {};
      }),
    };
    const store = new FallbackStore({
      primary,
      fallbacks: [{ get: () => new Promise<Uint8Array | null>((r) => { deliver = r; }) }],
    });

    const p1 = store.get(hash);
    const p2 = store.get(hash);
    await vi.waitFor(() => expect(deliver).toBeTypeOf('function'));
    deliver(payload);
    const [r1, r2] = await Promise.all([p1, p2]);
    r1![0] = 99;
    expect(r2![0]).toBe(1);

    let watched: Uint8Array | null = null;
    expect(typeof store.watch).toBe('function');
    store.watch!(hash, (d) => { watched = d; });
    expect(watched).toEqual(payload);

    const noWatchStore = new FallbackStore({ primary: makePrimary(), fallbacks: [] });
    expect(noWatchStore.watch).toBeUndefined();
  });
});
