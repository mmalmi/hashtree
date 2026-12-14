import { describe, expect, it, vi } from 'vitest';
import { blobData, sha256 } from '@hashtree/core';
import { P2PBridge, type P2PBridgeRequest } from '../src/p2pBridge.js';
import { P2PPeerRoutes } from '../src/p2pPeerRoutes.js';

describe('P2PPeerRoutes aggregateRouting & P2PBridge timeout cancellation', () => {
  it('delegates read() without peerId when aggregateRouting is true while preserving peerList()', async () => {
    const requests: P2PBridgeRequest[] = [];
    const payload = new Uint8Array([9, 8, 7, 6]);
    const hash = await sha256(payload);

    let bridge!: P2PBridge;
    bridge = new P2PBridge({
      fetchTimeoutMs: 5_000,
      peerListTimeoutMs: 5_000,
      respond: (req) => {
        requests.push(req);
        if (req.type === 'p2pPeerList') {
          queueMicrotask(() => bridge.resolvePeerList(req.requestId, ['peer-a', 'peer-b']));
        } else if (req.type === 'p2pFetch') {
          queueMicrotask(() => bridge.resolveFetch(req.requestId, payload));
        }
      },
    });
    const routes = new P2PPeerRoutes(bridge);
    routes.setEnabled(true, true, true);

    expect(await routes.peerList()).toEqual(['peer-a', 'peer-b']);
    const reply = await routes.read({ hash, htl: 4 });
    expect(reply).toEqual(blobData(payload));

    const fetchReq = requests.find((r): r is Extract<P2PBridgeRequest, { type: 'p2pFetch' }> => r.type === 'p2pFetch');
    expect(fetchReq).toBeDefined();
    expect(fetchReq?.peerId).toBeUndefined();
  });

  it('sends p2pFetchCancel when P2PBridge fetchTimeoutMs fires', async () => {
    vi.useFakeTimers();
    try {
      const requests: P2PBridgeRequest[] = [];
      const hash = await sha256(new Uint8Array([1, 2, 3]));
      const bridge = new P2PBridge({
        fetchTimeoutMs: 100,
        peerListTimeoutMs: 100,
        respond: (req) => { requests.push(req); },
      });
      bridge.setEnabled(true);

      const pending = bridge.fetch({ hash, htl: 2 });
      const rejected = expect(pending).rejects.toThrow('timed out');
      await vi.advanceTimersByTimeAsync(100);
      await rejected;

      const cancel = requests.find((r) => r.type === 'p2pFetchCancel');
      expect(cancel).toBeDefined();
    } finally {
      vi.useRealTimers();
    }
  });
});
