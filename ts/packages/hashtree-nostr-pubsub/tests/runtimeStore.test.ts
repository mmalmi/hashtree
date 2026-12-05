import { describe, expect, it } from 'vitest';
import { MemoryStore } from '@hashtree/core';
import { createNostrRuntime, verifyNostrEvent } from 'nostr-pubsub';
import { finalizeEvent } from 'nostr-tools/pure';
import { HashtreeRuntimeEventStore, type HashtreeRuntimeState } from '../src/runtimeStore.js';

const secret = new Uint8Array(32).fill(7);
const event = (created_at: number, kind = 1) => finalizeEvent({
  created_at, kind, tags: [['d', 'docs']], content: `entry ${created_at}`,
}, secret);

function fixture() {
  const blocks = new MemoryStore();
  let state: HashtreeRuntimeState | null = null;
  const metadata = {
    load: async () => structuredClone(state),
    save: async (next: HashtreeRuntimeState) => { state = structuredClone(next); },
  };
  return { blocks, open: () => new HashtreeRuntimeEventStore(blocks, metadata) };
}

describe('Hashtree runtime event persistence', () => {
  it('queries saved indexes and pending publications after reopening without a network', async () => {
    const db = fixture();
    const first = db.open();
    const signed = event(10);
    await first.put(signed);
    await first.putPending({ event: JSON.parse(JSON.stringify(signed)), attempts: 2, updatedAt: 100, relays: ['wss://relay.example'] });
    await first.close();
    const reopened = db.open();
    expect((await reopened.query([{ authors: [signed.pubkey], '#d': ['docs'] }])).map((entry) => entry.id)).toEqual([signed.id]);
    expect(await reopened.listPending()).toEqual([{ event: JSON.parse(JSON.stringify(signed)), attempts: 2, updatedAt: 100, relays: ['wss://relay.example'] }]);
    await reopened.deletePending(signed.id);
    expect(await db.open().listPending()).toEqual([]);
    expect(await db.open().query([{ ids: [signed.id] }])).toHaveLength(1);
  });

  it('preserves independent delivery scopes across updates and reopening', async () => {
    const db = fixture();
    const first = db.open();
    const signed = event(10);
    await first.putPending({ event: signed, relays: ['wss://one.example'], attempts: 1, updatedAt: 10 });
    await Promise.all(['two', 'three'].map(source => first.updatePending(signed.id, row => ({
      ...row!, additionalScopes: [...(row!.additionalScopes ?? []), { sources: [source], attempts: 1, updatedAt: 20 }],
    }))));
    const reopened = db.open();
    const [entry] = await reopened.listPending();
    expect(entry?.relays).toEqual(['wss://one.example']);
    expect(entry?.additionalScopes?.map(scope => scope.sources)).toEqual([['two'], ['three']]);
    await reopened.updatePending(signed.id, () => undefined);
    expect(await db.open().listPending()).toEqual([]);
  });

  it('retains duplicate relay history and updates retry metadata after reopening', async () => {
    const db = fixture();
    const signed = event(10, 7368);
    const first = db.open();
    await first.put(signed);
    await first.putPending({ event: signed, attempts: 1, updatedAt: 10 });
    await first.close();
    const reopened = db.open();
    await reopened.put(structuredClone(signed));
    await reopened.putPending({ event: structuredClone(signed), attempts: 2, updatedAt: 20 });
    expect((await reopened.query([{ kinds: [7368], authors: [signed.pubkey] }])).map(value => value.id)).toEqual([signed.id]);
    expect(await reopened.listPending()).toMatchObject([{ event: { id: signed.id }, attempts: 2, updatedAt: 20 }]);
  });

  it('returns repeated remote history through the production runtime after an index restart', async () => {
    const db = fixture();
    const signed = event(10, 7368);
    const source = {
      id: 'relay-fixture',
      query: async () => ({ complete: true, events: [{ event: verifyNostrEvent(signed), source: { id: 'relay-fixture', kind: 'relay' as const }, priority: 0 }] }),
    };
    for (let attempt = 0; attempt < 2; attempt++) {
      const runtime = createNostrRuntime({ store: db.open(), sources: [source] });
      try {
        const result = await runtime.query([{ kinds: [7368], authors: [signed.pubkey] }], { cache: 'network-only' });
        expect(result.complete).toBe(true);
        expect(result.events.map(value => value.id)).toEqual([signed.id]);
      } finally { await runtime.close(); }
    }
  });

  it('removes events from all indexes and keeps the newest replaceable root', async () => {
    const db = fixture();
    const store = db.open();
    const oldRoot = event(10, 30064);
    const newRoot = event(20, 30064);
    await store.put(oldRoot);
    await store.put(newRoot);
    expect((await store.query([{ kinds: [30064] }])).map((entry) => entry.id)).toEqual([newRoot.id]);
    await store.delete([oldRoot.id]);
    expect(await store.query([{ authors: [newRoot.pubkey] }])).toHaveLength(1);
    await store.delete([newRoot.id]);
    expect(await db.open().query([{}])).toEqual([]);
  });

  it('keeps event blocks referenced by another retained index when replacing outbox history', async () => {
    const db = fixture();
    const store = db.open();
    const saved = event(10, 30064);
    const queued = event(20, 30064);
    await store.put(saved);
    await store.putPending({ event: saved, attempts: 0, updatedAt: 10 });
    await store.putPending({ event: queued, attempts: 0, updatedAt: 20 });
    await store.close();
    const reopened = db.open();
    expect((await reopened.query([{ kinds: [30064] }])).map((entry) => entry.id)).toEqual([saved.id]);
    expect((await reopened.listPending()).map(({ event }) => event.id)).toEqual([queued.id]);
  });

  it('serializes concurrent writes without losing an index entry', async () => {
    const store = fixture().open();
    await Promise.all([store.put(event(1)), store.put(event(2)), store.put(event(3))]);
    expect((await store.query([{}])).map((entry) => entry.created_at)).toEqual([3, 2, 1]);
  });

  it('batches multi-id deletes, avoids O(N^2) outbox scans, and releases withLock before reading immutable roots', async () => {
    const blocks = new MemoryStore();
    let state: HashtreeRuntimeState | null = null;
    let lockHeld = false;
    let lockHeldDuringBlockRead = false;
    let getCount = 0;
    const trackedBlocks = {
      put: (h: Uint8Array, d: Uint8Array) => blocks.put(h, d),
      get: (h: Uint8Array) => {
        getCount += 1;
        if (lockHeld) lockHeldDuringBlockRead = true;
        return blocks.get(h);
      },
      has: (h: Uint8Array) => blocks.has(h),
      delete: (h: Uint8Array) => blocks.delete(h),
    };
    const storage = {
      load: async () => structuredClone(state),
      save: async (next: HashtreeRuntimeState) => { state = structuredClone(next); },
      withLock: async <T>(op: () => Promise<T>): Promise<T> => {
        lockHeld = true;
        try {
          return await op();
        } finally {
          lockHeld = false;
        }
      },
    };
    const store = new HashtreeRuntimeEventStore(trackedBlocks, storage);

    const events = Array.from({ length: 10 }, (_, i) => event(100 + i, 1));
    for (const ev of events) {
      await store.put(ev);
    }
    // Batch delete 6 IDs in one commit
    await store.delete(events.slice(0, 6).map((ev) => ev.id));

    lockHeldDuringBlockRead = false;
    const remaining = await store.query([{}]);
    expect(remaining.map((ev) => ev.id).sort()).toEqual(events.slice(6).map((ev) => ev.id).sort());
    expect(lockHeldDuringBlockRead).toBe(false);

    // Outbox putPending for replaceable events drops superseded older entry and rejects older late entry
    const newer = event(200, 30064);
    const older = event(150, 30064);
    await store.putPending({ event: newer, attempts: 1, updatedAt: 200 });
    await store.putPending({ event: older, attempts: 1, updatedAt: 150 });
    expect((await store.listPending()).map((entry) => entry.event.id)).toEqual([newer.id]);

    // Regular pending events do not trigger O(N^2) full-blob re-reads
    getCount = 0;
    for (const ev of events) {
      await store.putPending({ event: ev, attempts: 1, updatedAt: ev.created_at });
    }
    expect(getCount).toBeLessThan(200);
    expect(await store.listPending()).toHaveLength(11);
  });
});
