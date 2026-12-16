import { afterEach, describe, expect, it, vi } from 'vitest';
import { BlossomStore, type BlossomSigner } from '../src/store/blossom.js';
import { sha256 } from '../src/hash.js';
import { toHex } from '../src/types.js';
import type { Hash } from '../src/types.js';

const DATA = new Uint8Array([1, 2, 3, 4, 5]);

async function makeHash(): Promise<Hash> {
  return await sha256(DATA) as Hash;
}

async function makeHashFor(data: Uint8Array): Promise<Hash> {
  return await sha256(data) as Hash;
}

function makeResponse(status: number, body?: Uint8Array, jsonBody?: unknown): Response {
  const textBody = jsonBody === undefined ? '' : JSON.stringify(jsonBody);
  return {
    ok: status >= 200 && status < 300,
    status,
    arrayBuffer: async () => (body ?? new Uint8Array()).buffer,
    text: async () => textBody,
    json: async () => {
      if (jsonBody === undefined) {
        throw new SyntaxError('Unexpected end of JSON input');
      }
      return jsonBody;
    },
  } as Response;
}

function makeBatchResponse(hash: Hash, data: Uint8Array): Response {
  const body = new Uint8Array(8 + 4 + 32 + 8 + data.length);
  body.set(new Uint8Array([72, 84, 66, 68, 86, 49, 0, 0]), 0); // HTBDV1\0\0
  const view = new DataView(body.buffer);
  view.setUint32(8, 1, false);
  body.set(hash, 12);
  view.setBigUint64(44, BigInt(data.length), false);
  body.set(data, 52);
  return makeResponse(200, body);
}

const signer: BlossomSigner = async () => ({
  kind: 24242,
  created_at: 1,
  content: '',
  tags: [],
  pubkey: '0'.repeat(64),
  id: '1'.repeat(64),
  sig: '2'.repeat(128),
});

describe('BlossomStore', () => {
  afterEach(() => {
    vi.unstubAllGlobals();
    vi.useRealTimers();
  });

  it('prefers a single best read server instead of blasting every server', async () => {
    vi.useFakeTimers();
    const hash = await makeHash();

    const fetchMock = vi.fn((input: string | URL | RequestInfo) => {
      const url = String(input);
      if (url.startsWith('https://fast.example/')) {
        return new Promise<Response>((resolve) => {
          setTimeout(() => resolve(makeResponse(200, DATA)), 20);
        });
      }
      if (url.startsWith('https://slow.example/')) {
        return new Promise<Response>((resolve) => {
          setTimeout(() => resolve(makeResponse(200, DATA)), 200);
        });
      }
      return Promise.resolve(makeResponse(404));
    });

    vi.stubGlobal('fetch', fetchMock);

    const store = new BlossomStore({
      servers: [
        { url: 'https://slow.example', read: true },
        { url: 'https://fast.example', read: true },
      ],
    });

    const readPromise = store.get(hash);
    await vi.advanceTimersByTimeAsync(20);

    await expect(readPromise).resolves.toEqual(DATA);
    expect(fetchMock).toHaveBeenCalledTimes(1);
    expect(String(fetchMock.mock.calls[0]?.[0])).toContain('https://fast.example/');
  });

  it('recovers from a cached raw 404 with one cache-reload request', async () => {
    const hash = await makeHash();
    const rawUrl = `https://cdn.example/${toHex(hash)}.bin`;
    const fetchMock = vi.fn((input: string | URL | RequestInfo, init?: RequestInit) => {
      expect(String(input)).toBe(rawUrl);
      if (init?.cache === 'reload') {
        return Promise.resolve(makeResponse(200, DATA));
      }
      expect(init?.cache).toBeUndefined();
      return Promise.resolve(makeResponse(404));
    });
    vi.stubGlobal('fetch', fetchMock);

    const store = new BlossomStore({
      servers: [{ url: 'https://cdn.example', read: true }],
    });

    await expect(store.get(hash)).resolves.toEqual(DATA);
    expect(fetchMock).toHaveBeenCalledTimes(2);
    expect(fetchMock.mock.calls.map(([url, init]) => ({
      url: String(url),
      cache: init?.cache,
    }))).toEqual([
      { url: rawUrl, cache: undefined },
      { url: rawUrl, cache: 'reload' },
    ]);
  });

  it('does not cache-reload a successful raw response', async () => {
    const hash = await makeHash();
    const rawUrl = `https://cdn.example/${toHex(hash)}.bin`;
    const fetchMock = vi.fn(() => Promise.resolve(makeResponse(200, DATA)));
    vi.stubGlobal('fetch', fetchMock);

    const store = new BlossomStore({
      servers: [{ url: 'https://cdn.example', read: true }],
    });

    await expect(store.get(hash)).resolves.toEqual(DATA);
    expect(fetchMock).toHaveBeenCalledTimes(1);
    expect(fetchMock).toHaveBeenCalledWith(
      rawUrl,
      expect.not.objectContaining({ cache: 'reload' }),
    );
  });

  it('cache-reloads a raw 404 only once when the blob is genuinely missing', async () => {
    const hash = await makeHash();
    const rawUrl = `https://cdn.example/${toHex(hash)}.bin`;
    const fetchMock = vi.fn(() => Promise.resolve(makeResponse(404)));
    vi.stubGlobal('fetch', fetchMock);

    const store = new BlossomStore({
      servers: [{ url: 'https://cdn.example', read: true }],
    });

    await expect(store.get(hash)).resolves.toBeNull();
    const rawCalls = fetchMock.mock.calls.filter(([url]) => String(url) === rawUrl);
    expect(rawCalls).toHaveLength(2);
    expect(rawCalls.map(([, init]) => init?.cache)).toEqual([undefined, 'reload']);
  });

  it('falls through immediately when the preferred server returns 404', async () => {
    vi.useFakeTimers();
    const hash = await makeHash();

    const fetchMock = vi.fn((input: string | URL | RequestInfo) => {
      const url = String(input);
      if (url.startsWith('https://aaa-missing.example/')) {
        return Promise.resolve(makeResponse(404));
      }
      if (url.startsWith('https://zzz-later.example/')) {
        return new Promise<Response>((resolve) => {
          setTimeout(() => resolve(makeResponse(200, DATA)), 10);
        });
      }
      return Promise.resolve(makeResponse(404));
    });

    vi.stubGlobal('fetch', fetchMock);

    const store = new BlossomStore({
      servers: [
        { url: 'https://aaa-missing.example', read: true },
        { url: 'https://zzz-later.example', read: true },
      ],
    });

    const readPromise = store.get(hash);
    await vi.advanceTimersByTimeAsync(10);

    await expect(readPromise).resolves.toEqual(DATA);
    expect(fetchMock.mock.calls.map(([url]) => String(url))).toEqual([
      expect.stringContaining('https://aaa-missing.example/'),
      expect.stringContaining('https://aaa-missing.example/'),
      'https://aaa-missing.example/blob/batch',
      expect.stringContaining('https://zzz-later.example/'),
    ]);
    expect(fetchMock.mock.calls[0]?.[1]?.cache).toBeUndefined();
    expect(fetchMock.mock.calls[1]?.[1]?.cache).toBe('reload');
  });

  it('falls back to blob batch download when hash URLs are blocked', async () => {
    const hash = await makeHash();
    const hashHex = toHex(hash);

    const fetchMock = vi.fn((input: string | URL | RequestInfo, init?: RequestInit) => {
      const url = String(input);
      if (url === `https://cdn.example/${hashHex}.bin`) {
        return Promise.reject(new TypeError('Blocked by client'));
      }
      if (url === 'https://cdn.example/blob/batch') {
        expect(init?.method).toBe('POST');
        expect(init?.body).toBe(JSON.stringify({ hashes: [hashHex] }));
        return Promise.resolve(makeBatchResponse(hash, DATA));
      }
      return Promise.resolve(makeResponse(404));
    });

    vi.stubGlobal('fetch', fetchMock);

    const store = new BlossomStore({
      servers: [{ url: 'https://cdn.example', read: true }],
    });

    await expect(store.get(hash)).resolves.toEqual(DATA);
    expect(fetchMock.mock.calls.map(([url]) => String(url))).toEqual([
      `https://cdn.example/${hashHex}.bin`,
      'https://cdn.example/blob/batch',
    ]);
  });

  it('can prefer blob batch downloads before raw hash URLs', async () => {
    const hash = await makeHash();
    const hashHex = toHex(hash);

    const fetchMock = vi.fn((input: string | URL | RequestInfo, init?: RequestInit) => {
      const url = String(input);
      if (url === 'https://cdn.example/blob/batch') {
        expect(init?.method).toBe('POST');
        expect(init?.body).toBe(JSON.stringify({ hashes: [hashHex] }));
        return Promise.resolve(makeBatchResponse(hash, DATA));
      }
      return Promise.resolve(makeResponse(404));
    });

    vi.stubGlobal('fetch', fetchMock);

    const store = new BlossomStore({
      servers: [{ url: 'https://cdn.example', read: true, preferBatchReads: true }],
    });

    await expect(store.get(hash)).resolves.toEqual(DATA);
    expect(fetchMock.mock.calls.map(([url]) => String(url))).toEqual([
      'https://cdn.example/blob/batch',
    ]);
  });

  it('hedges to a fallback server when the preferred server stalls', async () => {
    vi.useFakeTimers();
    const firstData = DATA;
    const secondData = new Uint8Array([9, 8, 7, 6, 5]);
    const firstHash = await sha256(firstData) as Hash;
    const secondHash = await sha256(secondData) as Hash;
    const firstHashHex = toHex(firstHash);
    const secondHashHex = toHex(secondHash);

    const fetchMock = vi.fn((input: string | URL | RequestInfo) => {
      const url = String(input);
      if (url === `https://fast.example/${firstHashHex}.bin`) {
        return new Promise<Response>((resolve) => {
          setTimeout(() => resolve(makeResponse(200, firstData)), 10);
        });
      }
      if (url === `https://fast.example/${secondHashHex}.bin`) {
        return new Promise<Response>(() => {});
      }
      if (url === `https://slow.example/${secondHashHex}.bin`) {
        return new Promise<Response>((resolve) => {
          setTimeout(() => resolve(makeResponse(200, secondData)), 10);
        });
      }
      return Promise.resolve(makeResponse(404));
    });

    vi.stubGlobal('fetch', fetchMock);

    const store = new BlossomStore({
      servers: [
        { url: 'https://slow.example', read: true },
        { url: 'https://fast.example', read: true },
      ],
    });

    const warmRead = store.get(firstHash);
    await vi.advanceTimersByTimeAsync(10);
    await expect(warmRead).resolves.toEqual(firstData);

    const hedgedRead = store.get(secondHash);
    await vi.advanceTimersByTimeAsync(74);
    expect(fetchMock).toHaveBeenCalledTimes(2);

    await vi.advanceTimersByTimeAsync(1);
    expect(fetchMock).toHaveBeenCalledTimes(3);

    await vi.advanceTimersByTimeAsync(10);
    await expect(hedgedRead).resolves.toEqual(secondData);
  });

  it('returns a miss only when every attempted read server explicitly misses', async () => {
    const hash = await makeHash();
    vi.stubGlobal('fetch', vi.fn(() => Promise.resolve(makeResponse(404))));
    const store = new BlossomStore({
      servers: [
        { url: 'https://one.example', read: true },
        { url: 'https://two.example', read: true },
      ],
    });

    await expect(store.get(hash)).resolves.toBeNull();
  });

  it('preserves network failure as uncertainty when no server returns data', async () => {
    const hash = await makeHash();
    vi.stubGlobal('fetch', vi.fn((input: string | URL | RequestInfo) => (
      String(input).startsWith('https://offline.example/')
        ? Promise.reject(new Error('network offline'))
        : Promise.resolve(makeResponse(404))
    )));
    const store = new BlossomStore({
      servers: [
        { url: 'https://offline.example', read: true },
        { url: 'https://missing.example', read: true },
      ],
    });

    await expect(store.get(hash)).rejects.toThrow(/network offline|uncertain/i);
  });

  it('preserves corrupt server data as an error rather than a miss', async () => {
    const hash = await makeHash();
    vi.stubGlobal('fetch', vi.fn(() => Promise.resolve(makeResponse(
      200,
      new Uint8Array([9, 9, 9]),
    ))));
    const store = new BlossomStore({
      servers: [{ url: 'https://corrupt.example', read: true }],
    });

    await expect(store.get(hash)).rejects.toThrow(/hash mismatch|corrupt/i);
  });

  it('preserves a malformed successful batch response as an error', async () => {
    const hash = await makeHash();
    vi.stubGlobal('fetch', vi.fn((input: string | URL | RequestInfo) => (
      String(input).endsWith('/blob/batch')
        ? Promise.resolve(makeResponse(200, new Uint8Array([1, 2, 3])))
        : Promise.resolve(makeResponse(404))
    )));
    const store = new BlossomStore({
      servers: [{ url: 'https://malformed.example', read: true, preferBatchReads: true }],
    });

    await expect(store.get(hash)).rejects.toThrow(/batch|malformed|short/i);
  });

  it('aborts stalled upload requests', async () => {
    vi.useFakeTimers();
    const hash = await makeHash();
    const uploadEvents: string[] = [];

    const fetchMock = vi.fn((_input: string | URL | RequestInfo, init?: RequestInit) => (
      new Promise<Response>((_resolve, reject) => {
        const signal = init?.signal;
        if (signal instanceof AbortSignal) {
          signal.addEventListener('abort', () => reject(signal.reason), { once: true });
        }
      })
    ));

    vi.stubGlobal('fetch', fetchMock);

    const store = new BlossomStore({
      servers: [{ url: 'https://write.example', write: true }],
      signer,
      putTimeoutMs: 5,
      onUploadProgress: (_serverUrl, status) => uploadEvents.push(status),
    });

    const putPromise = store.put(hash, DATA);
    await vi.advanceTimersByTimeAsync(5);

    await expect(putPromise).rejects.toThrow(/Blossom upload failed/);
    expect(fetchMock).toHaveBeenCalledWith(
      'https://write.example/upload',
      expect.objectContaining({
        method: 'PUT',
        signal: expect.any(AbortSignal),
      }),
    );
    expect(uploadEvents).toEqual(['failed']);
  });

  it('waits for write server backoff instead of failing the next upload immediately', async () => {
    vi.useFakeTimers();
    const firstHash = await makeHash();
    const secondData = new Uint8Array([6, 7, 8, 9]);
    const secondHash = await makeHashFor(secondData);
    const secondHashHex = toHex(secondHash);

    const fetchMock = vi
      .fn()
      .mockResolvedValueOnce(makeResponse(503, undefined, { error: 'busy' }))
      .mockResolvedValueOnce(makeResponse(201, undefined, { sha256: secondHashHex }));
    vi.stubGlobal('fetch', fetchMock);

    const store = new BlossomStore({
      servers: [{ url: 'https://write.example', write: true }],
      signer,
    });

    await expect(store.put(firstHash, DATA)).rejects.toThrow(/Blossom upload failed/);

    const secondPut = store.put(secondHash, secondData);
    await vi.advanceTimersByTimeAsync(999);
    expect(fetchMock).toHaveBeenCalledTimes(1);

    await vi.advanceTimersByTimeAsync(1);
    await expect(secondPut).resolves.toBe(true);
    expect(fetchMock).toHaveBeenCalledTimes(2);
  });

  it('bounds concurrent writes without serializing every upload behind one request', async () => {
    const hash = await makeHash();
    const hashHex = toHex(hash);
    const pending: Array<(response: Response) => void> = [];
    const fetchMock = vi.fn(() => new Promise<Response>((resolve) => pending.push(resolve)));
    vi.stubGlobal('fetch', fetchMock);

    const store = new BlossomStore({
      servers: [{ url: 'https://write.example', write: true }],
      signer,
      maxConcurrentWrites: 2,
    });

    const first = store.put(hash, DATA);
    const second = store.put(hash, DATA);
    const third = store.put(hash, DATA);

    await vi.waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(2));
    expect(pending).toHaveLength(2);

    pending.shift()!(makeResponse(201, undefined, { sha256: hashHex }));
    await vi.waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(3));
    pending.shift()!(makeResponse(201, undefined, { sha256: hashHex }));
    pending.shift()!(makeResponse(201, undefined, { sha256: hashHex }));

    await expect(Promise.all([first, second, third])).resolves.toEqual([true, true, true]);
  });

  it('treats 201 upload responses as newly stored', async () => {
    const hash = await makeHash();
    const hashHex = toHex(hash);
    const uploadEvents: string[] = [];

    const fetchMock = vi.fn(() => Promise.resolve(makeResponse(201, undefined, { sha256: hashHex })));
    vi.stubGlobal('fetch', fetchMock);

    const store = new BlossomStore({
      servers: [{ url: 'https://write.example', write: true }],
      signer,
      onUploadProgress: (_serverUrl, status) => uploadEvents.push(status),
    });

    await expect(store.put(hash, DATA)).resolves.toBe(true);
    expect(fetchMock).toHaveBeenCalledWith('https://write.example/upload', expect.objectContaining({ method: 'PUT' }));
    expect(uploadEvents).toEqual(['uploaded']);
  });

  it('treats BUD-02 200 upload responses as already stored', async () => {
    const hash = await makeHash();
    const hashHex = toHex(hash);
    const uploadEvents: string[] = [];

    const fetchMock = vi.fn(() => Promise.resolve(makeResponse(200, undefined, { sha256: hashHex })));
    vi.stubGlobal('fetch', fetchMock);

    const store = new BlossomStore({
      servers: [{ url: 'https://write.example', write: true }],
      signer,
      onUploadProgress: (_serverUrl, status) => uploadEvents.push(status),
    });

    await expect(store.put(hash, DATA)).resolves.toBe(false);
    expect(uploadEvents).toEqual(['skipped']);
  });

  it('accepts legacy 409 upload responses as already stored', async () => {
    const hash = await makeHash();
    const uploadEvents: string[] = [];

    const fetchMock = vi.fn(() => Promise.resolve(makeResponse(409)));
    vi.stubGlobal('fetch', fetchMock);

    const store = new BlossomStore({
      servers: [{ url: 'https://write.example', write: true }],
      signer,
      onUploadProgress: (_serverUrl, status) => uploadEvents.push(status),
    });

    await expect(store.put(hash, DATA)).resolves.toBe(false);
    expect(uploadEvents).toEqual(['skipped']);
  });

  it('coalesces concurrent reads into one POST /blob/batch request and handles partial misses', async () => {
    const items = await Promise.all(
      Array.from({ length: 12 }, async (_, i) => {
        const data = new Uint8Array([i + 1, i + 2, i + 3, i + 4]);
        const hash = await makeHashFor(data);
        return { hash, hashHex: toHex(hash), data };
      }),
    );
    const missingData = new Uint8Array([99, 98, 97]);
    const missingHash = await makeHashFor(missingData);
    const byHex = new Map(items.map((item) => [item.hashHex, item]));

    const batchCalls: string[][] = [];
    const fetchMock = vi.fn(async (input: string | URL | RequestInfo, init?: RequestInit) => {
      const url = String(input);
      if (url === 'https://batch.example/blob/batch' && init?.method === 'POST') {
        const parsed = JSON.parse(String(init.body)) as { hashes: string[] };
        batchCalls.push(parsed.hashes);
        const found = parsed.hashes
          .map((h) => byHex.get(h))
          .filter((item): item is (typeof items)[number] => item !== undefined);
        const total = 12 + found.reduce((sum, item) => sum + 40 + item.data.length, 0);
        const body = new Uint8Array(total);
        body.set(new Uint8Array([72, 84, 66, 68, 86, 49, 0, 0]), 0);
        const view = new DataView(body.buffer);
        view.setUint32(8, found.length, false);
        let offset = 12;
        for (const item of found) {
          body.set(item.hash, offset);
          offset += 32;
          view.setBigUint64(offset, BigInt(item.data.length), false);
          offset += 8;
          body.set(item.data, offset);
          offset += item.data.length;
        }
        return makeResponse(200, body);
      }
      return makeResponse(404);
    });
    vi.stubGlobal('fetch', fetchMock);

    const store = new BlossomStore({
      servers: [{ url: 'https://batch.example', read: true, preferBatchReads: true }],
    });

    const results = await Promise.all([
      ...items.map((item) => store.get(item.hash)),
      store.get(missingHash),
    ]);

    expect(results.slice(0, items.length)).toEqual(items.map((item) => item.data));
    expect(results[items.length]).toBeNull();
    expect(batchCalls).toHaveLength(1);
    expect(batchCalls[0]).toHaveLength(items.length + 1);
  });

  it.each([400, 401, 403, 404, 405, 501])(
    'stays compatible with standard Blossom servers returning HTTP %i on POST /blob/batch',
    async (batchStatus) => {
      const presentData = new Uint8Array([11, 22, 33, 44]);
      const presentHash = await makeHashFor(presentData);
      const presentHex = toHex(presentHash);
      const missing1 = await makeHashFor(new Uint8Array([55, 66, 77]));
      const missing2 = await makeHashFor(new Uint8Array([88, 99, 111]));

      let batchPosts = 0;
      const fetchMock = vi.fn(async (input: string | URL | RequestInfo, init?: RequestInit) => {
        const url = String(input);
        if (url === 'https://standard.example/blob/batch' && init?.method === 'POST') {
          batchPosts += 1;
          return makeResponse(batchStatus);
        }
        if (url === `https://standard.example/${presentHex}.bin`) {
          return makeResponse(200, presentData);
        }
        return makeResponse(404);
      });
      vi.stubGlobal('fetch', fetchMock);

      // Even if preferBatchReads is enabled against a standard Blossom server,
      // reads fall back to standard GET /{hash}.bin and remember batch is unsupported.
      const preferredStore = new BlossomStore({
        servers: [{ url: 'https://standard.example', read: true, preferBatchReads: true }],
      });
      await expect(preferredStore.get(presentHash)).resolves.toEqual(presentData);
      await expect(preferredStore.get(missing1)).resolves.toBeNull();
      await expect(preferredStore.get(missing2)).resolves.toBeNull();
      expect(batchPosts).toBe(1);

      // Default (preferBatchReads: false): 404 miss probes once, returns null (not error),
      // and skips POST /blob/batch on subsequent misses.
      batchPosts = 0;
      const defaultStore = new BlossomStore({
        servers: [{ url: 'https://standard.example', read: true }],
      });
      await expect(defaultStore.get(missing1)).resolves.toBeNull();
      await expect(defaultStore.get(missing2)).resolves.toBeNull();
      expect(batchPosts).toBe(1);
    },
  );

  it('treats CORS-blocked POST /blob/batch as unsupported when standard GET succeeds', async () => {
    const presentData = new Uint8Array([12, 34, 56]);
    const presentHash = await makeHashFor(presentData);
    const presentHex = toHex(presentHash);
    const missing1 = await makeHashFor(new Uint8Array([78, 90]));
    const missing2 = await makeHashFor(new Uint8Array([90, 78]));

    let batchPosts = 0;
    const fetchMock = vi.fn(async (input: string | URL | RequestInfo, init?: RequestInit) => {
      const url = String(input);
      if (url === 'https://cors-standard.example/blob/batch' && init?.method === 'POST') {
        batchPosts += 1;
        throw new TypeError('Failed to fetch');
      }
      if (url === `https://cors-standard.example/${presentHex}.bin`) {
        return makeResponse(200, presentData);
      }
      return makeResponse(404);
    });
    vi.stubGlobal('fetch', fetchMock);

    const store = new BlossomStore({
      servers: [{ url: 'https://cors-standard.example', read: true }],
    });
    await expect(store.get(missing1)).resolves.toBeNull();
    await expect(store.get(missing2)).resolves.toBeNull();
    await expect(store.get(presentHash)).resolves.toEqual(presentData);
    expect(batchPosts).toBe(1);

    batchPosts = 0;
    const preferredStore = new BlossomStore({
      servers: [{ url: 'https://cors-standard.example', read: true, preferBatchReads: true }],
    });
    await expect(preferredStore.get(presentHash)).resolves.toEqual(presentData);
    await expect(preferredStore.get(missing1)).resolves.toBeNull();
    expect(batchPosts).toBe(1);
  });

  it('aborts in-flight read fetches immediately when caller AbortSignal fires', async () => {
    const hash = await makeHashFor(new Uint8Array([1, 2, 3, 4]));
    let observedSignal: AbortSignal | undefined;
    const fetchMock = vi.fn((_input: string | URL | RequestInfo, init?: RequestInit) => {
      observedSignal = init?.signal ?? undefined;
      return new Promise<Response>((_resolve, reject) => {
        const onAbort = () => reject(observedSignal?.reason ?? new DOMException('Aborted', 'AbortError'));
        if (observedSignal?.aborted) {
          onAbort();
          return;
        }
        observedSignal?.addEventListener('abort', onAbort, { once: true });
      });
    });
    vi.stubGlobal('fetch', fetchMock);

    const store = new BlossomStore({
      servers: [{ url: 'https://hanging.example', read: true }],
      getTimeoutMs: 10_000,
    });
    const caller = new AbortController();
    const pending = store.get(hash, caller.signal);
    await Promise.resolve();
    expect(fetchMock).toHaveBeenCalledTimes(1);
    expect(observedSignal?.aborted).toBe(false);

    caller.abort(new Error('hedged route won'));
    await expect(pending).rejects.toThrow(/hedged route won|abort/i);
    expect(observedSignal?.aborted).toBe(true);
  });

  it('throws instead of returning null when all read servers are in backoff and skips batch on 503', async () => {
    const hash1 = await makeHashFor(new Uint8Array([9, 8, 7]));
    const hash2 = await makeHashFor(new Uint8Array([6, 5, 4]));
    const fetchMock = vi.fn(async () => makeResponse(503));
    vi.stubGlobal('fetch', fetchMock);

    const store = new BlossomStore({
      servers: [{ url: 'https://down.example', read: true }],
    });

    await expect(store.get(hash1)).rejects.toThrow();
    // 503 must NOT fall back to POST /blob/batch.
    expect(fetchMock.mock.calls.some(([url]) => String(url).includes('/blob/batch'))).toBe(false);
    expect(store.isReadServerInBackoff('https://down.example')).toBe(true);
    expect(store.hasAvailableReadServer()).toBe(false);

    const callsBefore = fetchMock.mock.calls.length;
    await expect(store.get(hash2)).rejects.toThrow(/backoff/i);
    expect(fetchMock.mock.calls.length).toBe(callsBefore);
  });

  it('coalesces concurrent raw GETs while isolating per-caller AbortSignal and buffers', async () => {
    const hash = await makeHash();
    let resolveFetch!: (res: Response) => void;
    let observedSignal: AbortSignal | undefined;
    const fetchMock = vi.fn((_input: string | URL | RequestInfo, init?: RequestInit) => {
      observedSignal = init?.signal ?? undefined;
      return new Promise<Response>((resolve) => {
        resolveFetch = resolve;
      });
    });
    vi.stubGlobal('fetch', fetchMock);

    const store = new BlossomStore({
      servers: [{ url: 'https://cdn.example', read: true }],
    });

    const c1 = new AbortController();
    const c2 = new AbortController();
    const p1 = store.get(hash, c1.signal);
    const p2 = store.get(hash, c2.signal);
    const p3 = store.get(hash);

    expect(fetchMock).toHaveBeenCalledTimes(1);
    c1.abort(new Error('caller-1 cancelled'));
    await expect(p1).rejects.toThrow(/caller-1 cancelled/);
    // Underlying fetch must stay alive because p2 and p3 are still waiting.
    expect(observedSignal?.aborted).toBe(false);

    resolveFetch(makeResponse(200, DATA));
    const [r2, r3] = await Promise.all([p2, p3]);
    expect(r2).toEqual(DATA);
    expect(r3).toEqual(DATA);
    r2![0] = 99;
    expect(r3![0]).toBe(DATA[0]);
  });

  it('probes has() in parallel across read servers and aborts remaining probes on first hit', async () => {
    vi.useFakeTimers();
    const hash = await makeHash();
    let slowAborted = false;
    const fetchMock = vi.fn((input: string | URL | RequestInfo, init?: RequestInit) => {
      const url = String(input);
      if (url.startsWith('https://fast-hit.example/')) {
        return new Promise<Response>((resolve) => {
          setTimeout(() => resolve(makeResponse(200)), 10);
        });
      }
      return new Promise<Response>((resolve, reject) => {
        const id = setTimeout(() => resolve(makeResponse(404)), 200);
        init?.signal?.addEventListener('abort', () => {
          slowAborted = true;
          clearTimeout(id);
          reject(init.signal?.reason ?? new DOMException('Aborted', 'AbortError'));
        }, { once: true });
      });
    });
    vi.stubGlobal('fetch', fetchMock);

    const store = new BlossomStore({
      servers: [
        { url: 'https://slow-a.example', read: true },
        { url: 'https://slow-b.example', read: true },
        { url: 'https://fast-hit.example', read: true },
      ],
    });

    const hasPromise = store.has(hash);
    await vi.advanceTimersByTimeAsync(10);
    await expect(hasPromise).resolves.toBe(true);
    expect(slowAborted).toBe(true);
  });

  it('handles multi-chunk ReadableStream with content-length and applies timeout on delete()', async () => {
    const payload = new Uint8Array([10, 20, 30, 40, 50, 60]);
    const hash = await makeHashFor(payload);
    let deleteSignal: AbortSignal | null | undefined;
    const fetchMock = vi.fn((_input: string | URL | RequestInfo, init?: RequestInit) => {
      if (init?.method === 'DELETE') {
        deleteSignal = init.signal;
        return Promise.resolve(makeResponse(200));
      }
      const chunks = [payload.subarray(0, 2), payload.subarray(2, 4), payload.subarray(4)];
      let idx = 0;
      const stream = new ReadableStream<Uint8Array>({
        pull(controller) {
          if (idx < chunks.length) controller.enqueue(chunks[idx++]!);
          else controller.close();
        },
      });
      return Promise.resolve(new Response(stream, {
        status: 200,
        headers: { 'content-length': String(payload.length) },
      }));
    });
    vi.stubGlobal('fetch', fetchMock);

    const store = new BlossomStore({
      servers: [{ url: 'https://cdn.example', read: true, write: true }],
      signer,
    });

    await expect(store.get(hash)).resolves.toEqual(payload);
    await expect(store.delete(hash)).resolves.toBe(true);
    expect(deleteSignal).toBeInstanceOf(AbortSignal);
  });

  it('expires hashAttempts failures after TTL instead of permanently blackholing a hash', async () => {
    vi.useFakeTimers();
    const hash = await makeHash();
    const hashHex = toHex(hash);
    let fail = true;
    const fetchMock = vi.fn(() => (
      fail
        ? Promise.resolve(makeResponse(503, undefined, { error: 'down' }))
        : Promise.resolve(makeResponse(201, undefined, { sha256: hashHex }))
    ));
    vi.stubGlobal('fetch', fetchMock);

    const store = new BlossomStore({
      servers: [{ url: 'https://write.example', write: true }],
      signer,
    });

    for (let i = 0; i < 4; i += 1) {
      const p = store.put(hash, DATA);
      const settled = p.catch((e) => e);
      await vi.advanceTimersByTimeAsync(60_000);
      expect(await settled).toBeInstanceOf(Error);
    }

    // Within TTL, 5th attempt short-circuits to false
    await expect(store.put(hash, DATA)).resolves.toBe(false);

    // After TTL (5 min) and backoff expire, upload succeeds
    fail = false;
    await vi.advanceTimersByTimeAsync(5 * 60_000 + 1);
    await expect(store.put(hash, DATA)).resolves.toBe(true);
  });

  it('fans out writes to all write servers without blocking on a hung secondary server', async () => {
    const hash = await makeHashFor(DATA);
    const hashHex = toHex(hash);
    const signer = vi.fn(async (draft: any) => ({ ...draft, pubkey: 'a'.repeat(64), id: 'b'.repeat(64), sig: 'c'.repeat(128) }));
    const uploadedServers: string[] = [];
    let resolveSlow: ((response: Response) => void) | undefined;

    const fetchMock = vi.fn((input: string | URL) => {
      const url = String(input);
      if (url === 'https://fast.example/upload') {
        uploadedServers.push('https://fast.example');
        return Promise.resolve(makeResponse(201, undefined, { sha256: hashHex }));
      }
      if (url === 'https://slow.example/upload') {
        return new Promise<Response>((resolve) => {
          resolveSlow = (res) => {
            uploadedServers.push('https://slow.example');
            resolve(res);
          };
        });
      }
      throw new Error(`unexpected url ${url}`);
    });
    vi.stubGlobal('fetch', fetchMock);

    const store = new BlossomStore({
      servers: [
        { url: 'https://fast.example', write: true },
        { url: 'https://slow.example', write: true },
      ],
      signer,
    });

    // put() resolves immediately once the fast server confirms, without waiting on the slow server.
    await expect(store.put(hash, DATA)).resolves.toBe(true);
    expect(uploadedServers).toEqual(['https://fast.example']);
    expect(signer).toHaveBeenCalledTimes(1);

    // Slow secondary server still completes cleanly in the background.
    resolveSlow?.(makeResponse(201, undefined, { sha256: hashHex }));
    await Promise.resolve();
    await Promise.resolve();
    expect(uploadedServers).toEqual(['https://fast.example', 'https://slow.example']);
  });
});
