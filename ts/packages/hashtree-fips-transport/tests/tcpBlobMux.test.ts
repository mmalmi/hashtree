import { describe, expect, it, vi } from 'vitest';
import { MemoryStore, sha256, toHex, type Hash } from '@hashtree/core';
import {
  FipsTcpEndpoint,
  type FipsDatagramEndpoint,
  type FipsServiceContext,
} from '@fips/tcp';
import {
  TCP_BLOB_SERVICE_PORT,
  TcpBlobTransport,
  decodeTcpBlobRequest,
  encodeTcpBlobResponseHeader,
} from '../src/tcpBlobTransport.js';
import { createFipsWorkerP2PProvider } from '../src/workerProvider.js';

function createDirectBus(oneWayDelayMs = 0) {
  const handlers = new Map<string, (ctx: FipsServiceContext) => Promise<void> | void>();
  const makeEndpoint = (peerId: string): FipsDatagramEndpoint => ({
    registerService(port, handler) {
      const key = `${peerId}:${port}`;
      handlers.set(key, handler);
      return () => {
        if (handlers.get(key) === handler) handlers.delete(key);
      };
    },
    async sendDatagram({ dst, srcPort, dstPort, payload }) {
      const copy = payload.slice();
      const deliver = () => {
        const handler = handlers.get(`${dst}:${dstPort}`);
        if (handler) {
          void handler({ src: peerId, peerId, srcPort: srcPort ?? dstPort, dstPort, payload: copy });
        }
      };
      if (oneWayDelayMs <= 0) queueMicrotask(deliver);
      else setTimeout(deliver, oneWayDelayMs);
    },
  });
  const peerA = '11'.repeat(32);
  const peerB = '22'.repeat(32);
  return { peerA, peerB, endpointA: makeEndpoint(peerA), endpointB: makeEndpoint(peerB) };
}

describe('TCP/FIPS v2 multiplexed blob transport', () => {
  it('reuses a single persistent v2 connection across sequential blob fetches', async () => {
    const bus = createDirectBus();
    const serverStore = new MemoryStore();
    const server = new TcpBlobTransport({ endpoint: bus.endpointB, localStore: serverStore, timeoutMs: 2_000 });
    const client = new TcpBlobTransport({
      endpoint: bus.endpointA,
      localStore: new MemoryStore(),
      timeoutMs: 2_000,
      skipLocalLookup: true,
      skipLocalCacheWrite: true,
    });
    const connectSpy = vi.spyOn((client as unknown as { tcp: FipsTcpEndpoint }).tcp, 'connect');
    try {
      for (let i = 0; i < 6; i += 1) {
        const payload = new Uint8Array(4096).fill(i + 1);
        const hash = await sha256(payload) as Hash;
        await serverStore.put(hash, payload);
        await expect(client.get(hash, [bus.peerB], 0)).resolves.toEqual(payload);
      }
      expect(connectSpy).toHaveBeenCalledTimes(1);
    } finally {
      await Promise.all([client.close(), server.close()]);
    }
  });

  it('interleaves small blobs ahead of an active large blob transfer without head-of-line blocking', async () => {
    const bus = createDirectBus(2);
    const serverStore = new MemoryStore();
    const large = new Uint8Array(512 * 1024);
    for (let i = 0; i < large.length; i += 1) large[i] = i & 0xff;
    const small = new Uint8Array(2048).fill(0x7a);
    const largeHash = await sha256(large) as Hash;
    const smallHash = await sha256(small) as Hash;
    await serverStore.put(largeHash, large);
    await serverStore.put(smallHash, small);

    // Rate-limit server uploads below the large blob size so it spans >1s past the
    // initial 1s token bucket while a small interleaved blob finishes quickly.
    const server = new TcpBlobTransport({
      endpoint: bus.endpointB,
      localStore: serverStore,
      timeoutMs: 4_000,
      getUploadLimitBytesPerSecond: () => 256 * 1024,
    });
    const client = new TcpBlobTransport({
      endpoint: bus.endpointA,
      localStore: new MemoryStore(),
      timeoutMs: 4_000,
      skipLocalLookup: true,
      skipLocalCacheWrite: true,
    });
    try {
      const order: string[] = [];
      const largePromise = client.get(largeHash, [bus.peerB], 0).then((data) => {
        order.push('large');
        return data;
      });
      await new Promise((resolve) => setTimeout(resolve, 25));
      const smallPromise = client.get(smallHash, [bus.peerB], 0).then((data) => {
        order.push('small');
        return data;
      });
      const [gotLarge, gotSmall] = await Promise.all([largePromise, smallPromise]);
      expect(gotLarge).toEqual(large);
      expect(gotSmall).toEqual(small);
      expect(order).toEqual(['small', 'large']);
    } finally {
      await Promise.all([client.close(), server.close()]);
    }
  });

  it('cancels one in-flight v2 request via CANCEL while keeping the persistent connection warm', async () => {
    const bus = createDirectBus();
    const fastData = new TextEncoder().encode('warm-connection-fast-blob');
    const fastHash = await sha256(fastData) as Hash;
    const slowHash = await sha256(new TextEncoder().encode('slow-cancellable-blob')) as Hash;
    let slowAborted = false;

    const server = new TcpBlobTransport({
      endpoint: bus.endpointB,
      localStore: new MemoryStore(),
      timeoutMs: 3_000,
      serveBlob: async (hash, _peer, signal) => {
        if (toHex(hash) === toHex(fastHash)) return fastData;
        return new Promise((_resolve, reject) => {
          signal.addEventListener('abort', () => {
            slowAborted = true;
            reject(signal.reason);
          }, { once: true });
        });
      },
    });
    const client = new TcpBlobTransport({
      endpoint: bus.endpointA,
      localStore: new MemoryStore(),
      timeoutMs: 3_000,
      skipLocalLookup: true,
      skipLocalCacheWrite: true,
    });
    const connectSpy = vi.spyOn((client as unknown as { tcp: FipsTcpEndpoint }).tcp, 'connect');
    try {
      // Establish warm v2 connection first.
      await expect(client.get(fastHash, [bus.peerB], 0)).resolves.toEqual(fastData);
      expect(connectSpy).toHaveBeenCalledTimes(1);

      const caller = new AbortController();
      const slow = client.get(slowHash, [bus.peerB], 0, caller.signal);
      await new Promise((resolve) => setTimeout(resolve, 20));
      caller.abort(new Error('caller cancelled'));
      await expect(slow).rejects.toThrow(/caller cancelled/);

      // Server receives CANCEL and aborts its handler; next request reuses the same connection.
      await vi.waitFor(() => { expect(slowAborted).toBe(true); });
      await expect(client.get(fastHash, [bus.peerB], 0)).resolves.toEqual(fastData);
      expect(connectSpy).toHaveBeenCalledTimes(1);
    } finally {
      await Promise.all([client.close(), server.close()]);
    }
  });

  it('automatically falls back to v1 and caches v1-only capability for legacy peers', async () => {
    const bus = createDirectBus();
    const payload = new TextEncoder().encode('legacy-v1-blob-payload');
    const hash = await sha256(payload) as Hash;
    const legacyTcp = new FipsTcpEndpoint(bus.endpointB, TCP_BLOB_SERVICE_PORT);
    let stopped = false;
    let v1Connections = 0;

    // Minimal v1-only peer: rejects v2 (closes socket on non-v1 header), serves v1 requests.
    const acceptLoop = (async () => {
      while (!stopped) {
        const conn = await legacyTcp.accept();
        if (conn === undefined) {
          await new Promise((resolve) => setTimeout(resolve, 5));
          continue;
        }
        void (async () => {
          const chunks: Uint8Array[] = [];
          let got = 0;
          const deadline = Date.now() + 2_000;
          while (got < 36 && Date.now() < deadline && !stopped) {
            const part = await legacyTcp.read(conn, 36 - got);
            if (part.byteLength > 0) {
              chunks.push(part);
              got += part.byteLength;
              if (chunks[0]![1] !== undefined && chunks[0]![1] !== 1) {
                await legacyTcp.abort(conn);
                return;
              }
            } else {
              await new Promise((resolve) => setTimeout(resolve, 5));
            }
          }
          if (got < 36) {
            await legacyTcp.abort(conn);
            return;
          }
          const req = new Uint8Array(36);
          let off = 0;
          for (const c of chunks) { req.set(c, off); off += c.byteLength; }
          const decoded = decodeTcpBlobRequest(req);
          v1Connections += 1;
          const found = toHex(decoded.hash) === toHex(hash);
          await legacyTcp.write(conn, encodeTcpBlobResponseHeader(found, found ? payload.byteLength : 0));
          if (found) await legacyTcp.write(conn, payload);
          await legacyTcp.close(conn);
        })();
      }
    })();

    const client = new TcpBlobTransport({
      endpoint: bus.endpointA,
      localStore: new MemoryStore(),
      timeoutMs: 2_000,
      skipLocalLookup: true,
      skipLocalCacheWrite: true,
    });
    const connectSpy = vi.spyOn((client as unknown as { tcp: FipsTcpEndpoint }).tcp, 'connect');
    try {
      await expect(client.get(hash, [bus.peerB], 0)).resolves.toEqual(payload);
      expect(v1Connections).toBe(1);
      const connectsAfterFirst = connectSpy.mock.calls.length;
      expect(connectsAfterFirst).toBe(2); // 1 rejected v2 probe + 1 v1 fallback

      // Second fetch goes straight to v1 (only 1 new connect, no wasted v2 attempt).
      await expect(client.get(hash, [bus.peerB], 0)).resolves.toEqual(payload);
      expect(v1Connections).toBe(2);
      expect(connectSpy.mock.calls.length).toBe(connectsAfterFirst + 1);
    } finally {
      stopped = true;
      await client.close();
      await legacyTcp.dispose();
      await acceptLoop;
    }
  });

  it('refreshes idle timeout on streaming progress so a slow transfer exceeding attemptTimeoutMs succeeds', async () => {
    const bus = createDirectBus();
    const payload = new Uint8Array(192 * 1024);
    for (let i = 0; i < payload.length; i += 1) payload[i] = (i * 13) & 0xff;
    const hash = await sha256(payload) as Hash;
    const serverStore = new MemoryStore();
    await serverStore.put(hash, payload);

    // 192 KiB at 256 KiB/s takes ~750ms, well past attemptTimeoutMs = 300ms (timeoutMs = 600ms).
    const server = new TcpBlobTransport({
      endpoint: bus.endpointB,
      localStore: serverStore,
      timeoutMs: 2_000,
      getUploadLimitBytesPerSecond: () => 256 * 1024,
    });
    const client = new TcpBlobTransport({
      endpoint: bus.endpointA,
      localStore: new MemoryStore(),
      timeoutMs: 600,
      skipLocalLookup: true,
      skipLocalCacheWrite: true,
    });
    try {
      await expect(client.get(hash, [bus.peerB], 0)).resolves.toEqual(payload);
    } finally {
      await Promise.all([client.close(), server.close()]);
    }
  });

  it('fetches from already admitted explicit routes without stalling behind a slow candidate probe', async () => {
    const bus = createDirectBus();
    const payload = new TextEncoder().encode('non-blocking-discovery-blob');
    const hash = await sha256(payload) as Hash;
    const serverStore = new MemoryStore();
    await serverStore.put(hash, payload);

    const server = new TcpBlobTransport({ endpoint: bus.endpointB, localStore: serverStore, timeoutMs: 2_000 });
    const silentCandidate = '33'.repeat(32);
    const provider = createFipsWorkerP2PProvider({
      node: bus.endpointA,
      localStore: new MemoryStore(),
      requestTimeoutMs: 2_000,
      providerRoutes: [{ peerId: bus.peerB, htl: 0, priority: 1 }],
      candidatePeerIds: () => [silentCandidate],
      skipLocalLookup: true,
      skipLocalCacheWrite: true,
    });
    try {
      const started = Date.now();
      await expect(provider.fetch(toHex(hash))).resolves.toEqual(payload);
      // Must finish well under the 1,000ms probe timeout for silentCandidate.
      expect(Date.now() - started).toBeLessThan(400);
    } finally {
      provider.close();
      await server.close();
    }
  });

  it('recovers from a restarted peer via invalidatePeer and dead-session read timeout teardown', async () => {
    const bus = createDirectBus();
    const payload1 = new TextEncoder().encode('before-peer-reload');
    const payload2 = new TextEncoder().encode('after-silent-peer-restart');
    const payload3 = new TextEncoder().encode('after-invalidated-peer-reload');
    const [hash1, hash2, hash3] = await Promise.all([
      sha256(payload1) as Promise<Hash>,
      sha256(payload2) as Promise<Hash>,
      sha256(payload3) as Promise<Hash>,
    ]);

    const store1 = new MemoryStore();
    await store1.put(hash1, payload1);
    const server1 = new TcpBlobTransport({ endpoint: bus.endpointB, localStore: store1, timeoutMs: 2_000 });
    const client = new TcpBlobTransport({
      endpoint: bus.endpointA,
      localStore: new MemoryStore(),
      timeoutMs: 900,
      skipLocalLookup: true,
      skipLocalCacheWrite: true,
    });
    let server2: TcpBlobTransport | undefined;
    let server3: TcpBlobTransport | undefined;
    try {
      await expect(client.get(hash1, [bus.peerB], 0)).resolves.toEqual(payload1);

      // Simulate silent peer restart with the exact same peerId (stale half-open TCP session).
      await server1.close();
      const store2 = new MemoryStore();
      await store2.put(hash2, payload2);
      server2 = new TcpBlobTransport({ endpoint: bus.endpointB, localStore: store2, timeoutMs: 2_000 });
      await expect(client.get(hash2, [bus.peerB], 0)).resolves.toEqual(payload2);

      // Simulate browser peer disconnect/reconnect calling invalidatePeer(): recovers immediately without timeout.
      await server2.close();
      server2 = undefined;
      client.invalidatePeer(bus.peerB);
      const store3 = new MemoryStore();
      await store3.put(hash3, payload3);
      server3 = new TcpBlobTransport({ endpoint: bus.endpointB, localStore: store3, timeoutMs: 2_000 });
      const started = Date.now();
      await expect(client.get(hash3, [bus.peerB], 0)).resolves.toEqual(payload3);
      expect(Date.now() - started).toBeLessThan(400);
    } finally {
      await Promise.all([
        client.close(),
        server1.close().catch(() => undefined),
        server2?.close().catch(() => undefined),
        server3?.close().catch(() => undefined),
      ]);
    }
  });
});
