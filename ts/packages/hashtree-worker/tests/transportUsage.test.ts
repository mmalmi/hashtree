import { describe, expect, it } from 'vitest';
import {
  DEFAULT_TRANSPORT_USAGE_STORAGE_KEY,
  TransportUsageLedger,
  classifyPeerTransport,
  getTransportUsageTotals,
} from '../src/transportUsage.js';

describe('TransportUsageLedger', () => {
  it('supports custom storageKey, batched writes, retention refresh, and idle write skipping', () => {
    const backing = new Map<string, string>();
    let writes = 0;
    const storage = {
      getItem: (k: string) => backing.get(k) ?? null,
      setItem: (k: string, v: string) => {
        writes += 1;
        backing.set(k, v);
      },
      removeItem: (k: string) => {
        backing.delete(k);
      },
    };

    const ledger = new TransportUsageLedger(storage, 'test-app:transport-usage:v1');
    expect(
      ledger.recordSources([
        { sourceKey: 'relay:a', transport: 'relay', bytesSent: 100, bytesReceived: 250 },
        { sourceKey: 'blossom:total', transport: 'blossom', bytesSent: 50, bytesReceived: 500 },
      ], 1000),
    ).toBe(true);
    expect(writes).toBe(1);
    expect(backing.has('test-app:transport-usage:v1')).toBe(true);

    const revBefore = ledger.revision;
    expect(
      ledger.recordSources([
        { sourceKey: 'relay:a', transport: 'relay', bytesSent: 100, bytesReceived: 250 },
      ], 2000),
    ).toBe(false);
    expect(writes).toBe(1);
    expect(ledger.revision).toBe(revBefore);

    const refreshAt = 1000 + 60 * 60 * 1000;
    ledger.recordSource('relay:a', 'relay', 100, 250, refreshAt);
    expect(writes).toBe(2);

    ledger.recordSource('relay:a', 'relay', 140, 350, refreshAt + 1000);
    const totals = getTransportUsageTotals(ledger.snapshot());
    expect(totals.session.bytesSent).toBe(40);
    expect(totals.session.bytesReceived).toBe(100);
    expect(totals.lifetime.bytesSent).toBe(190);
    expect(totals.lifetime.bytesReceived).toBe(850);

    let idleWrites = 0;
    const idleLedger = new TransportUsageLedger(
      { getItem: () => null, setItem: () => { idleWrites += 1; }, removeItem: () => {} },
      { skipZeroInitialSample: true, sourceRefreshIntervalMs: Number.POSITIVE_INFINITY },
    );
    expect(
      idleLedger.recordSources([{ sourceKey: 'peer:1', transport: 'webrtc', bytesSent: 0, bytesReceived: 0 }], 1000),
    ).toBe(false);
    expect(idleWrites).toBe(0);
    expect(
      idleLedger.recordSources([{ sourceKey: 'peer:1', transport: 'webrtc', bytesSent: 50, bytesReceived: 75 }], 2000),
    ).toBe(true);
    expect(idleWrites).toBe(1);
    expect(idleLedger.snapshot().session.webrtc.bytesSent).toBe(50);
    expect(idleLedger.snapshot().lifetime.webrtc.bytesReceived).toBe(75);
  });

  it('uses a generic htree default key and classifies bluetooth vs webrtc peers', () => {
    expect(DEFAULT_TRANSPORT_USAGE_STORAGE_KEY).toBe('htree:transport-usage:v1');
    expect(classifyPeerTransport('bluetooth')).toBe('bluetooth');
    expect(classifyPeerTransport('webrtc')).toBe('webrtc');
    expect(classifyPeerTransport('other')).toBe('webrtc');
  });
});
