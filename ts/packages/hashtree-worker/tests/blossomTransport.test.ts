import { afterEach, describe, expect, it, vi } from 'vitest';
import { BlossomTransport } from '../src/capabilities/blossomTransport.js';
import { sha256, toHex } from '@hashtree/core';

describe('BlossomTransport.fetch', () => {
  afterEach(() => {
    vi.useRealTimers();
    vi.unstubAllGlobals();
  });

  it('starts with the most promising read server instead of querying every server', async () => {
    const data = new TextEncoder().encode('parallel-blossom-thumb');
    const hashHex = toHex(await sha256(data));
    const fastBase = 'https://fast.example';
    const fetchMock = vi.fn((input: string | URL) => {
      const url = String(input);
      if (url === `${fastBase}/${hashHex}.bin`) {
        return Promise.resolve({
          ok: true,
          arrayBuffer: async () => data.buffer.slice(0),
        });
      }
      return Promise.resolve({
        ok: false,
        arrayBuffer: async () => new ArrayBuffer(0),
      });
    });
    vi.stubGlobal('fetch', fetchMock);

    const transport = new BlossomTransport([
      { url: fastBase, read: true, write: false },
      { url: 'https://slow.example', read: true, write: false },
    ]);

    const resultPromise = transport.fetch(hashHex);
    await Promise.resolve();
    await Promise.resolve();

    const requestedUrls = fetchMock.mock.calls.map(([url]) => String(url));
    expect(requestedUrls).toEqual([`${fastBase}/${hashHex}.bin`]);

    await expect(resultPromise).resolves.toEqual(data);
  });

  it('deduplicates concurrent fetches for the same hash', async () => {
    const data = new TextEncoder().encode('dedupe-blossom-thumb');
    const hashHex = toHex(await sha256(data));
    const base = 'https://fast.example';

    const fetchMock = vi.fn((input: string | URL) => {
      const url = String(input);
      if (url !== `${base}/${hashHex}.bin`) {
        return Promise.resolve({
          ok: false,
          arrayBuffer: async () => new ArrayBuffer(0),
        });
      }
      return Promise.resolve({
        ok: true,
        arrayBuffer: async () => data.buffer.slice(0),
      });
    });
    vi.stubGlobal('fetch', fetchMock);

    const transport = new BlossomTransport([
      { url: base, read: true, write: false },
    ], undefined, 60_000);

    const first = transport.fetch(hashHex);
    const second = transport.fetch(hashHex);

    const results = await Promise.all([first, second]);
    expect(results).toEqual([data, data]);
    expect(results[0]!.buffer).not.toBe(results[1]!.buffer);
    expect(fetchMock).toHaveBeenCalledTimes(1);
  });

  it('reads blob size with HEAD without downloading the body', async () => {
    const hashHex = 'b'.repeat(64);
    const base = 'https://fast.example';
    const fetchMock = vi.fn((_input: string | URL, init?: RequestInit) => Promise.resolve({
      ok: true,
      headers: new Headers({ 'content-length': '2097168' }),
      arrayBuffer: async () => {
        throw new Error('body should not be read');
      },
      method: init?.method,
    }));
    vi.stubGlobal('fetch', fetchMock);
    const transport = new BlossomTransport([{ url: base, read: true, write: false }]);

    await expect(transport.stat(hashHex)).resolves.toEqual({ size: 2_097_168 });
    expect(fetchMock).toHaveBeenCalledWith(`${base}/${hashHex}.bin`, expect.objectContaining({
      method: 'HEAD',
    }));
  });

  it('clears timed-out inflight reads so later retries can refetch', async () => {
    vi.useFakeTimers();
    const hashHex = 'a'.repeat(64);
    const base = 'https://slow.example';
    const fetchMock = vi.fn(() => new Promise(() => {}));
    vi.stubGlobal('fetch', fetchMock);

    const transport = new BlossomTransport([
      { url: base, read: true, write: false },
    ], undefined, 25);

    const first = transport.fetch(hashHex);
    const firstRejection = expect(first).rejects.toThrow(/timed out/i);
    await Promise.resolve();
    expect(fetchMock).toHaveBeenCalledTimes(1);

    await vi.advanceTimersByTimeAsync(25);
    await firstRejection;

    const second = transport.fetch(hashHex);
    const secondRejection = expect(second).rejects.toThrow(/timed out/i);
    await Promise.resolve();
    expect(fetchMock).toHaveBeenCalledTimes(2);

    await vi.advanceTimersByTimeAsync(25);
    await secondRejection;
  });

  it('limits concurrent read fetches across hashes', async () => {
    const base = 'https://throttled.example';
    const concurrencyLimit = 32;
    const payloads = Array.from({ length: concurrencyLimit + 8 }, (_, index) =>
      new TextEncoder().encode(`concurrent fetch ${index}`));
    const hashes = await Promise.all(payloads.map(async (data) => toHex(await sha256(data))));
    const payloadByHash = new Map(hashes.map((hash, index) => [hash, payloads[index]]));
    const releases: Array<() => void> = [];
    let active = 0;
    let maxActive = 0;

    const fetchMock = vi.fn((input: string | URL) => {
      const hash = String(input).split('/').pop()?.replace(/\.bin$/, '');
      const data = hash ? payloadByHash.get(hash) : undefined;
      active += 1;
      maxActive = Math.max(maxActive, active);
      return new Promise((resolve) => {
        releases.push(() => {
          active -= 1;
          resolve({
            ok: true,
            status: 200,
            arrayBuffer: async () => data!.buffer.slice(0),
          });
        });
      });
    });
    vi.stubGlobal('fetch', fetchMock);

    const transport = new BlossomTransport([
      { url: base, read: true, write: false },
    ]);

    const requests = hashes.map((hashHex) => transport.fetch(hashHex));

    await Promise.resolve();
    await Promise.resolve();

    expect(fetchMock).toHaveBeenCalledTimes(concurrencyLimit);
    expect(maxActive).toBe(concurrencyLimit);

    const firstBatch = releases.splice(0, releases.length);
    expect(firstBatch).toHaveLength(concurrencyLimit);
    for (const release of firstBatch) {
      release();
    }

    await vi.waitFor(() => {
      expect(fetchMock).toHaveBeenCalledTimes(hashes.length);
    });
    expect(active).toBe(hashes.length - concurrencyLimit);

    const secondBatch = releases.splice(0, releases.length);
    expect(secondBatch).toHaveLength(hashes.length - concurrencyLimit);
    for (const release of secondBatch) {
      release();
    }

    await expect(Promise.all(requests)).resolves.toEqual(payloads);
    expect(maxActive).toBeLessThanOrEqual(concurrencyLimit);
  }, 10_000);

  it('reuses BlossomStore backoff so failed servers are skipped on immediate retries', async () => {
    const data = new TextEncoder().encode('backoff-blossom-thumb');
    const hashHex = toHex(await sha256(data));
    const slowBase = 'https://slow.example';
    const fastBase = 'https://fast.example';
    let dataAvailable = false;

    const fetchMock = vi.fn((input: string | URL) => {
      const url = String(input);
      if (url === `${slowBase}/${hashHex}.bin`) {
        return Promise.reject(new Error('slow server offline'));
      }
      if (url === `${fastBase}/${hashHex}.bin`) {
        if (!dataAvailable) {
          return Promise.resolve({
            ok: false,
            status: 404,
            arrayBuffer: async () => new ArrayBuffer(0),
          });
        }
        return Promise.resolve({
          ok: true,
          status: 200,
          arrayBuffer: async () => data.buffer.slice(0),
        });
      }
      return Promise.resolve({
        ok: false,
        status: 404,
        arrayBuffer: async () => new ArrayBuffer(0),
      });
    });
    vi.stubGlobal('fetch', fetchMock);

    const transport = new BlossomTransport([
      { url: slowBase, read: true, write: false },
      { url: fastBase, read: true, write: false },
    ]);

    await expect(transport.fetch(hashHex)).rejects.toThrow(/slow server offline|uncertain/i);
    dataAvailable = true;
    await expect(transport.fetch(hashHex)).resolves.toEqual(data);

    const requestedUrls = fetchMock.mock.calls.map(([url]) => String(url));
    expect(requestedUrls.filter((url) => url === `${slowBase}/${hashHex}.bin`)).toHaveLength(1);
    expect(requestedUrls.filter((url) => url === `${fastBase}/${hashHex}.bin`)).toHaveLength(3);
  });

  it('aborts upstream fetch only when all deduplicated callers abort and skips backed-off servers in stat()', async () => {
    const data = new TextEncoder().encode('refcounted-abort-blob');
    const hashHex = toHex(await sha256(data));
    const downBase = 'https://down.example';
    let upstreamSignal: AbortSignal | undefined;
    let resolveFetch!: (value: Response) => void;

    const fetchMock = vi.fn((_input: string | URL, init?: RequestInit) => {
      if (init?.method === 'HEAD') {
        return Promise.resolve({ ok: true, status: 200, headers: new Headers({ 'content-length': '12' }) } as Response);
      }
      upstreamSignal = init?.signal ?? undefined;
      return new Promise<Response>((resolve, reject) => {
        resolveFetch = resolve;
        upstreamSignal?.addEventListener('abort', () => {
          reject(upstreamSignal?.reason ?? new DOMException('Aborted', 'AbortError'));
        }, { once: true });
      });
    });
    vi.stubGlobal('fetch', fetchMock);

    const transport = new BlossomTransport([{ url: downBase, read: true, write: false }], undefined, 5_000);
    const c1 = new AbortController();
    const c2 = new AbortController();
    const p1 = transport.fetch(hashHex, c1.signal);
    const p2 = transport.fetch(hashHex, c2.signal);
    await Promise.resolve();
    await Promise.resolve();
    expect(fetchMock).toHaveBeenCalledTimes(1);

    // Aborting only the first waiter must keep the shared upstream request alive.
    c1.abort(new Error('first cancelled'));
    await expect(p1).rejects.toThrow(/first cancelled/i);
    expect(upstreamSignal?.aborted).toBe(false);

    // Aborting the final waiter aborts the upstream fetch immediately.
    c2.abort(new Error('second cancelled'));
    await expect(p2).rejects.toThrow(/second cancelled/i);
    expect(upstreamSignal?.aborted).toBe(true);
    expect(resolveFetch).toBeTypeOf('function');

    // Trigger 503 backoff, then verify stat() skips the backed-off server without sending HEAD.
    fetchMock.mockReset();
    fetchMock.mockResolvedValue({ ok: false, status: 503, arrayBuffer: async () => new ArrayBuffer(0) } as Response);
    await expect(transport.fetch(hashHex)).rejects.toThrow();
    const callsAfter503 = fetchMock.mock.calls.length;
    await expect(transport.stat(hashHex)).resolves.toBeNull();
    expect(fetchMock.mock.calls.length).toBe(callsAfter503);
  });
});
