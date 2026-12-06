import { once } from 'node:events';
import * as nip44 from 'nostr-tools/nip44';
import { finalizeEvent, generateSecretKey, getPublicKey } from 'nostr-tools/pure';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { WebSocketServer } from 'ws';
import { clearIdentity, initIdentity, setIdentity } from '../src/relay/identity.js';
import { NostrManager } from '../src/relay/nostr.js';
import { clearConversationKeyCache, decrypt, encrypt } from '../src/relay/signing.js';
import type { SignedEvent } from '../src/relay/protocol.js';

function bytesToHex(bytes: Uint8Array): string {
  return [...bytes].map((byte) => byte.toString(16).padStart(2, '0')).join('');
}

afterEach(() => {
  vi.restoreAllMocks();
  clearConversationKeyCache();
  clearIdentity();
});

describe('worker signing NIP-44 cache', () => {
  it('reuses cached conversation keys across encrypt/decrypt and clears on identity change', async () => {
    const aliceSk = generateSecretKey();
    const alicePk = getPublicKey(aliceSk);
    const bobSk = generateSecretKey();
    const bobPk = getPublicKey(bobSk);
    const carolSk = generateSecretKey();
    const carolPk = getPublicKey(carolSk);

    const deriveSpy = vi.spyOn(nip44.v2.utils, 'getConversationKey');

    initIdentity(alicePk, bytesToHex(aliceSk));
    const ct1 = await encrypt(bobPk, 'hello-1');
    const ct2 = await encrypt(bobPk, 'hello-2');
    expect(deriveSpy).toHaveBeenCalledTimes(1);

    const pt1 = await decrypt(bobPk, ct1);
    const pt2 = await decrypt(bobPk, ct2);
    expect(pt1).toBe('hello-1');
    expect(pt2).toBe('hello-2');
    expect(deriveSpy).toHaveBeenCalledTimes(1);

    // Switching identity invalidates cached conversation keys
    setIdentity(carolPk, bytesToHex(carolSk));
    const ctCarol = await encrypt(bobPk, 'from-carol');
    expect(deriveSpy).toHaveBeenCalledTimes(2);
    expect(await decrypt(bobPk, ctCarol)).toBe('from-carol');
    expect(deriveSpy).toHaveBeenCalledTimes(2);

    // Explicit clear forces fresh derivation
    clearConversationKeyCache();
    expect(await decrypt(bobPk, ctCarol)).toBe('from-carol');
    expect(deriveSpy).toHaveBeenCalledTimes(3);
  });
});

describe('worker NostrManager (RelayPool)', () => {
  it('sends multi-filter REQ, verifies events, tracks relay stats, and publishes cleanly', async () => {
    const authorSk = generateSecretKey();
    const authorPk = getPublicKey(authorSk);
    const validEvent = finalizeEvent(
      { kind: 1, created_at: Math.floor(Date.now() / 1000), tags: [], content: 'verified' },
      authorSk,
    );
    const badEvent = { ...validEvent, id: 'f'.repeat(64) };

    const receivedFrames: unknown[][] = [];
    const wss = new WebSocketServer({ port: 0, host: '127.0.0.1' });
    await once(wss, 'listening');
    const addr = wss.address();
    if (!addr || typeof addr === 'string') throw new Error('Expected TCP port');
    const relayUrl = `ws://127.0.0.1:${addr.port}`;

    wss.on('connection', (ws) => {
      ws.on('message', (raw) => {
        const msg = JSON.parse(raw.toString()) as unknown[];
        receivedFrames.push(msg);
        if (msg[0] === 'REQ') {
          const subId = String(msg[1]);
          ws.send(JSON.stringify(['EVENT', subId, badEvent]));
          ws.send(JSON.stringify(['EVENT', subId, validEvent]));
          ws.send(JSON.stringify(['EOSE', subId]));
        } else if (msg[0] === 'EVENT') {
          const ev = msg[1] as SignedEvent;
          ws.send(JSON.stringify(['OK', ev.id, true, '']));
        }
      });
    });

    const manager = new NostrManager();
    try {
      manager.init([relayUrl]);
      const delivered: Array<{ subId: string; event: SignedEvent }> = [];
      let resolveEose!: () => void;
      const eosePromise = new Promise<void>((resolve) => { resolveEose = resolve; });

      manager.setOnEvent((subId, event) => delivered.push({ subId, event }));
      manager.setOnEose((subId) => {
        if (subId === 'multi') resolveEose();
      });

      manager.subscribe('multi', [
        { kinds: [1], authors: [authorPk] },
        { kinds: [30064], '#d': ['doc'] },
      ]);
      await eosePromise;

      const reqFrames = receivedFrames.filter((frame) => frame[0] === 'REQ');
      expect(reqFrames).toHaveLength(1);
      expect(reqFrames[0]).toHaveLength(4); // ['REQ', subId, filter1, filter2]

      expect(delivered).toHaveLength(1);
      expect(delivered[0]!.subId).toBe('multi');
      expect(delivered[0]!.event.id).toBe(validEvent.id);

      const published = finalizeEvent(
        { kind: 1, created_at: Math.floor(Date.now() / 1000), tags: [], content: 'outbound' },
        authorSk,
      );
      await manager.publish(published);

      const stats = manager.getRelayStats();
      expect(stats).toHaveLength(1);
      expect(stats[0]).toEqual({
        url: relayUrl,
        connected: true,
        eventsReceived: 2, // 2 EVENT frames received on wire (1 invalid dropped, 1 valid delivered)
        eventsSent: 1,
      });
    } finally {
      manager.close();
      await new Promise<void>((resolve) => wss.close(() => resolve()));
    }
  });
});
