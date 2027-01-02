import { describe, expect, it, vi } from 'vitest';
import { Buffer } from 'node:buffer';
import {
  BLOB_DEFAULT_HTL,
  BLOB_MAX_BYTES,
  BLOB_MAX_HTL,
  BLOB_NO_RESULT,
  BlossomBlobRoute,
  MemoryStore,
  StoreBlobRoute,
  blobData,
  blobReplyFromNullable,
  createBlobRequest,
  sha256,
  toHex,
  type BlobRouteContext,
  type Hash,
} from '../src/index.js';

const HASH = new Uint8Array(32) as Hash;

describe('blob route contract', () => {
  it('defaults remote requests to the native maximum HTL', () => {
    expect(BLOB_DEFAULT_HTL).toBe(10);
    expect(createBlobRequest(HASH)).toEqual({ hash: HASH, htl: BLOB_DEFAULT_HTL });
  });

  it('rejects HTL values outside the native range', () => {
    expect(() => createBlobRequest(HASH, -1)).toThrow(RangeError);
    expect(() => createBlobRequest(HASH, BLOB_MAX_HTL + 1)).toThrow(RangeError);
  });

  it('keeps an explicit route-local miss distinct from empty data', () => {
    expect(blobReplyFromNullable(null)).toBe(BLOB_NO_RESULT);
    expect(blobReplyFromNullable(new Uint8Array(0))).toEqual({
      type: 'data',
      data: new Uint8Array(0),
    });
  });

  it('adapts one store into a terminal route without interpreting HTL', async () => {
    const data = new Uint8Array([1, 2, 3]);
    const hash = await sha256(data) as Hash;
    const store = new MemoryStore();
    await store.put(hash, data);
    const route = new StoreBlobRoute('local', store);
    const context: BlobRouteContext = {
      signal: new AbortController().signal,
      deadlineMs: Date.now() + 1_000,
      attemptBudget: 1,
    };

    await expect(route.read(createBlobRequest(hash, 0), context)).resolves.toEqual(blobData(data));
    await expect(route.read(createBlobRequest(HASH, BLOB_MAX_HTL))).resolves.toBe(BLOB_NO_RESULT);
  });

  it('rejects corrupt and oversized store results', async () => {
    const data = new Uint8Array([4, 5, 6]);
    const hash = await sha256(data) as Hash;
    const corrupt = new StoreBlobRoute('corrupt', {
      put: async () => false,
      get: async () => new Uint8Array([9]),
      has: async () => true,
      delete: async () => false,
    });
    const oversized = new StoreBlobRoute('oversized', {
      put: async () => false,
      get: async () => new Uint8Array(BLOB_MAX_BYTES + 1),
      has: async () => true,
      delete: async () => false,
    });

    await expect(corrupt.read(createBlobRequest(hash))).rejects.toThrow(/wrong hash|mismatched/i);
    await expect(oversized.read(createBlobRequest(hash))).rejects.toThrow(/exceed/i);
  });

  it('detaches verified bytes from mutable Node Buffer responses', async () => {
    const remoteData = Buffer.from([1, 2, 3]);
    const hash = await sha256(remoteData);
    const route = new StoreBlobRoute('remote', {
      put: async () => false,
      get: async () => remoteData,
      has: async () => true,
      delete: async () => false,
    });

    const reply = await route.read(createBlobRequest(hash));
    remoteData.fill(9);

    expect(reply.type).toBe('data');
    if (reply.type === 'data') {
      expect(await sha256(reply.data)).toEqual(hash);
      expect(reply.data).toEqual(new Uint8Array([1, 2, 3]));
    }
  });

  it('reports whether StoreBlobRoute is backed by a specific store instance', () => {
    const local = new MemoryStore();
    const other = new MemoryStore();
    const route = new StoreBlobRoute('local', local);
    expect(route.usesStore(local)).toBe(true);
    expect(route.usesStore(other)).toBe(false);
  });

  it('enforces context.maxBytes and reports onChunk in StoreBlobRoute', async () => {
    const data = new Uint8Array([1, 2, 3, 4, 5]);
    const hash = await sha256(data) as Hash;
    const store = new MemoryStore();
    await store.put(hash, data);
    const route = new StoreBlobRoute('local', store);
    const chunks: number[] = [];

    const reply = await route.read(createBlobRequest(hash), {
      signal: new AbortController().signal,
      deadlineMs: Date.now() + 1_000,
      attemptBudget: 1,
      maxBytes: 5,
      onChunk: (bytes) => chunks.push(bytes),
    });
    expect(reply).toEqual(blobData(data));
    expect(chunks).toEqual([5]);

    await expect(route.read(createBlobRequest(hash), {
      signal: new AbortController().signal,
      deadlineMs: Date.now() + 1_000,
      attemptBudget: 1,
      maxBytes: 4,
    })).rejects.toThrow(/exceed/i);
  });
});

describe('BlossomBlobRoute', () => {
  it('uses hardened fetch options, falls back from .bin to bare hash on 404, and streams onChunk', async () => {
    const partA = new Uint8Array([10, 20, 30]);
    const partB = new Uint8Array([40, 50]);
    const full = new Uint8Array([10, 20, 30, 40, 50]);
    const hash = await sha256(full) as Hash;
    const hex = toHex(hash);

    const calls: Array<{ url: string; init?: RequestInit }> = [];
    const fetchMock = vi.fn(async (input: string | URL | Request, init?: RequestInit) => {
      const url = String(input);
      calls.push({ url, init });
      if (url.endsWith('.bin')) {
        return new Response(null, { status: 404 });
      }
      const stream = new ReadableStream<Uint8Array>({
        start(controller) {
          controller.enqueue(partA);
          controller.enqueue(partB);
          controller.close();
        },
      });
      return new Response(stream, { status: 200 });
    }) as unknown as typeof fetch;

    const route = new BlossomBlobRoute('https://cdn.example.test/', { fetch: fetchMock });
    expect(route.id).toBe('blossom:https://cdn.example.test');
    expect(route.groupId).toBe('blossom');

    const chunks: number[] = [];
    const reply = await route.read(createBlobRequest(hash), {
      signal: new AbortController().signal,
      deadlineMs: Date.now() + 2_000,
      attemptBudget: 1,
      maxBytes: 16,
      onChunk: (n) => chunks.push(n),
    });

    expect(reply).toEqual(blobData(full));
    expect(chunks).toEqual([3, 2]);
    expect(calls.map((c) => c.url)).toEqual([
      `https://cdn.example.test/${hex}.bin`,
      `https://cdn.example.test/${hex}`,
    ]);
    for (const call of calls) {
      expect(call.init?.redirect).toBe('error');
      expect(call.init?.credentials).toBe('omit');
      expect(call.init?.referrerPolicy).toBe('no-referrer');
    }
  });

  it('returns BLOB_NO_RESULT when all suffixes return 404 and rejects oversized, corrupt, or 5xx responses', async () => {
    const data = new Uint8Array([1, 2, 3, 4, 5, 6]);
    const hash = await sha256(data) as Hash;

    const missRoute = new BlossomBlobRoute('https://miss.example.test', {
      fetch: vi.fn(async () => new Response(null, { status: 404 })) as unknown as typeof fetch,
    });
    await expect(missRoute.read(createBlobRequest(hash))).resolves.toBe(BLOB_NO_RESULT);

    const errRoute = new BlossomBlobRoute('https://err.example.test', {
      fetch: vi.fn(async () => new Response(null, { status: 503 })) as unknown as typeof fetch,
    });
    await expect(errRoute.read(createBlobRequest(hash))).rejects.toThrow(/HTTP 503/);

    const corruptRoute = new BlossomBlobRoute('https://corrupt.example.test', {
      fetch: vi.fn(async () => new Response(new Uint8Array([9, 9, 9]), { status: 200 })) as unknown as typeof fetch,
    });
    await expect(corruptRoute.read(createBlobRequest(hash))).rejects.toThrow(/hash mismatch/i);

    const oversizedRoute = new BlossomBlobRoute('https://big.example.test', {
      fetch: vi.fn(async () => new Response(data, { status: 200 })) as unknown as typeof fetch,
    });
    await expect(oversizedRoute.read(createBlobRequest(hash), {
      signal: new AbortController().signal,
      deadlineMs: Date.now() + 2_000,
      attemptBudget: 1,
      maxBytes: 4,
    })).rejects.toThrow(/exceeds maximum size/i);
  });

  it('retries transient 503 and network errors up to maxAttempts and succeeds when recovered', async () => {
    const data = new Uint8Array([7, 8, 9, 10]);
    const hash = await sha256(data) as Hash;
    let calls = 0;
    const fetchMock = vi.fn(async () => {
      calls += 1;
      if (calls === 1) {
        return new Response(null, { status: 503, headers: { 'retry-after': '0' } });
      }
      if (calls === 2) {
        throw new TypeError('temporary socket drop');
      }
      return new Response(data, { status: 200 });
    }) as unknown as typeof fetch;

    const route = new BlossomBlobRoute('https://flaky.example.test', {
      fetch: fetchMock,
      maxAttempts: 3,
    });
    const reply = await route.read(createBlobRequest(hash));
    expect(reply).toEqual(blobData(data));
    expect(calls).toBe(3);
  });

  it('treats 404 on .bin followed by redirect TypeError on bare hash as BLOB_NO_RESULT', async () => {
    const data = new Uint8Array([11, 22, 33]);
    const hash = await sha256(data) as Hash;
    const logged: Array<{ error?: string }> = [];
    const fetchMock = vi.fn(async (input: string | URL | Request) => {
      const url = String(input);
      if (url.endsWith('.bin')) {
        return new Response(null, { status: 404 });
      }
      // Simulates cdn.iris.to returning 308 Permanent Redirect under redirect: 'error'.
      throw new TypeError('Failed to fetch');
    }) as unknown as typeof fetch;

    const route = new BlossomBlobRoute('https://cdn.example.test', {
      fetch: fetchMock,
      logger: (entry) => logged.push({ error: entry.error }),
    });
    await expect(route.read(createBlobRequest(hash))).resolves.toBe(BLOB_NO_RESULT);
    expect(logged).toEqual([{ error: '404' }]);
  });

  it('reads slow continuous streams past stallTimeoutMs and aborts when stalled', async () => {
    vi.useFakeTimers();
    try {
      const chunks = Array.from({ length: 6 }, (_, i) => new Uint8Array(64).fill(i + 1));
      const full = new Uint8Array(chunks.length * 64);
      chunks.forEach((chunk, i) => full.set(chunk, i * 64));
      const hash = await sha256(full) as Hash;

      let slowController!: ReadableStreamDefaultController<Uint8Array>;
      const slowFetch = vi.fn(async () => new Response(new ReadableStream<Uint8Array>({
        start(controller) {
          slowController = controller;
        },
      }), { status: 200 })) as unknown as typeof fetch;

      const slowRoute = new BlossomBlobRoute('https://slow.example.test', {
        fetch: slowFetch,
        stallTimeoutMs: 150,
        maxAttempts: 1,
      });
      const slowPromise = slowRoute.read(createBlobRequest(hash));
      for (const chunk of chunks) {
        await vi.advanceTimersByTimeAsync(100);
        slowController.enqueue(chunk);
      }
      slowController.close();
      await expect(slowPromise).resolves.toEqual(blobData(full));

      let stallController!: ReadableStreamDefaultController<Uint8Array>;
      const stallFetch = vi.fn(async () => new Response(new ReadableStream<Uint8Array>({
        start(controller) {
          stallController = controller;
        },
      }), { status: 200 })) as unknown as typeof fetch;

      const stallRoute = new BlossomBlobRoute('https://stall.example.test', {
        fetch: stallFetch,
        stallTimeoutMs: 150,
        maxAttempts: 1,
      });
      const stallPromise = stallRoute.read(createBlobRequest(hash));
      const rejection = expect(stallPromise).rejects.toThrow(/stalled/i);
      await vi.advanceTimersByTimeAsync(50);
      stallController.enqueue(chunks[0]!);
      await vi.advanceTimersByTimeAsync(200);
      await rejection;
    } finally {
      vi.useRealTimers();
    }
  });
});
