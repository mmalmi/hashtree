import { describe, expect, it } from 'vitest';
import {
  addHtreeSecurityHeaders,
  applyCrossOriginSwHeaders,
  buildImmutableFileRequest,
  buildMutableFileRequest,
  createSequentialStreamWriter,
  createSwFileBridge,
  hardenHtreeResponseHeaders,
  lookupWorkerPort,
  waitForWorkerPort,
  type SwMessageEventLike,
} from '../src/sw.js';

describe('SW file bridge runtime', () => {
  it('parses byte ranges for mutable and immutable file requests', () => {
    const mutable = buildMutableFileRequest({
      requestId: 'req-1',
      npub: 'npub1example',
      treeName: 'videos',
      filePath: 'video.mp4',
      rangeHeader: 'bytes=100-199',
      mimeType: 'video/mp4',
      forceDownload: false,
    });
    expect(mutable.start).toBe(100);
    expect(mutable.end).toBe(199);
    expect(mutable.npub).toBe('npub1example');

    const immutable = buildImmutableFileRequest({
      requestId: 'req-2',
      nhash: 'nhash1example',
      filePath: 'clip.webm',
      rangeHeader: null,
      mimeType: 'video/webm',
      forceDownload: true,
    });
    expect(immutable.start).toBe(0);
    expect(immutable.end).toBeUndefined();
    expect(immutable.download).toBe(true);
  });

  it('preserves chunk order and propagates reader cancellation via writer.closed', async () => {
    const written: number[] = [];
    let rejectClosed!: (reason?: unknown) => void;
    const closedPromise = new Promise((_resolve, reject) => {
      rejectClosed = reject;
    });
    const errors: unknown[] = [];
    let closedCount = 0;

    const streamWriter = createSequentialStreamWriter({
      writer: {
        async write(chunk) {
          written.push(chunk[0]!);
        },
        async close() {},
        async abort() {},
        closed: closedPromise,
      },
      onError: (error) => errors.push(error),
      onClosed: () => {
        closedCount += 1;
      },
    });

    streamWriter.enqueue(new Uint8Array([1]));
    streamWriter.enqueue(new Uint8Array([2]));
    await new Promise((resolve) => setTimeout(resolve, 10));
    expect(written).toEqual([1, 2]);

    rejectClosed(new Error('reader cancelled'));
    await new Promise((resolve) => setTimeout(resolve, 10));
    streamWriter.enqueue(new Uint8Array([3]));
    await new Promise((resolve) => setTimeout(resolve, 10));

    expect(written).toEqual([1, 2]);
    expect(errors).toHaveLength(1);
    expect(closedCount).toBe(1);
  });

  it('resolves worker ports immediately on event-driven subscription wakeup', async () => {
    let registered: string | null = null;
    let listener: (() => void) | null = null;

    const waitPromise = waitForWorkerPort(
      () => lookupWorkerPort({ byClientId: new Map(), byClientKey: new Map(), defaultPort: registered }),
      {
        timeoutMs: 2000,
        intervalMs: 500,
        subscribe(onUpdate) {
          listener = onUpdate;
          return () => {
            listener = null;
          };
        },
      },
    );

    registered = 'port-1';
    listener?.();

    expect(await waitPromise).toBe('port-1');
    expect(listener).toBeNull();
  });

  it('hardens active document MIME types and sanitizes Content-Disposition', () => {
    const raw = new Response('<script>alert(1)</script>', {
      status: 200,
      headers: {
        'Content-Type': 'text/html; charset=utf-8',
        'Access-Control-Allow-Origin': '*',
        'Content-Disposition': 'attachment; filename="bad\\"/name.html"',
      },
    });
    const hardened = addHtreeSecurityHeaders(raw);
    expect(hardened.headers.get('Access-Control-Allow-Origin')).toBeNull();
    expect(hardened.headers.get('Cross-Origin-Resource-Policy')).toBe('same-origin');
    expect(hardened.headers.get('X-Content-Type-Options')).toBe('nosniff');
    expect(hardened.headers.get('Content-Security-Policy') ?? '').toMatch(/^sandbox;/);
    expect(hardened.headers.get('Content-Disposition')).toBe('attachment; filename="bad___name.html"');

    const corsHeaders = new Headers();
    applyCrossOriginSwHeaders(corsHeaders);
    expect(corsHeaders.get('Access-Control-Allow-Origin')).toBe('*');
    expect(corsHeaders.get('Cross-Origin-Resource-Policy')).toBe('cross-origin');

    const binaryHeaders = new Headers({ 'Content-Type': 'application/octet-stream' });
    hardenHtreeResponseHeaders(binaryHeaders);
    expect(binaryHeaders.get('Content-Security-Policy')).toBe("script-src 'none'; frame-ancestors 'self'");
  });

  it('registers worker ports, notifies waiters immediately, and serves streamed responses', async () => {
    let messageHandler: ((event: SwMessageEventLike) => void) | null = null;
    const selfScope = {
      clients: {
        async get() {
          return undefined;
        },
        async matchAll() {
          return [];
        },
      },
      addEventListener(type: 'message', listener: (event: SwMessageEventLike) => void) {
        if (type === 'message') messageHandler = listener;
      },
    };

    const bridge = createSwFileBridge({
      selfScope,
      portTimeoutMs: 2000,
      streamInactivityTimeoutMs: 2000,
      portRegistrationWaitMs: 1000,
      portRegistrationRetryWaitMs: 500,
      portRegistrationIntervalMs: 50,
    });
    bridge.registerMessageHandler();

    const { port1, port2 } = new MessageChannel();
    port2.onmessage = (event) => {
      const req = event.data;
      port2.postMessage({
        type: 'headers',
        requestId: req.requestId,
        status: 200,
        headers: { 'Content-Type': 'text/plain' },
      });
      port2.postMessage({
        type: 'chunk',
        requestId: req.requestId,
        data: new TextEncoder().encode('hello world'),
      });
      port2.postMessage({ type: 'done', requestId: req.requestId });
    };

    const servePromise = bridge.serveFile(
      buildImmutableFileRequest({
        requestId: 'r-stream',
        nhash: 'nhash1test',
        filePath: 'hello.txt',
        rangeHeader: null,
        mimeType: 'text/plain',
        forceDownload: false,
      }),
      'client-1',
      'key-1',
    );

    queueMicrotask(() => {
      messageHandler?.({
        data: { type: 'REGISTER_WORKER_PORT', clientId: 'client-1', clientKey: 'key-1', port: port1 },
        ports: [port1],
        source: null,
      });
    });

    const response = await servePromise;
    expect(response.status).toBe(200);
    expect(response.headers.get('Cross-Origin-Resource-Policy')).toBe('same-origin');
    expect(await response.text()).toBe('hello world');
    port1.close();
    port2.close();
  });
});
