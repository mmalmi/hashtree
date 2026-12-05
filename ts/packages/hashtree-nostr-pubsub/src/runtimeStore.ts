import { toHex, type CID, type Store } from '@hashtree/core';
import { NostrEventStore, type NostrEventManifest } from '@hashtree/nostr';
import type {
  NostrEvent, NostrFilter, QueryOptions, RuntimeEventStore, RuntimeOutboxEntry,
} from 'nostr-pubsub';
import { HashtreeNostrEventReader } from './reader.js';

export interface HashtreeRuntimeState {
  root: CID | null;
  outboxRoot: CID | null;
  pending: Array<Omit<RuntimeOutboxEntry, 'event'> & { id: string }>;
}

/** Persist the small root pointer atomically; events remain in Hashtree's indexes. */
export interface HashtreeRuntimeStateStorage {
  load(): Promise<HashtreeRuntimeState | null>;
  save(state: HashtreeRuntimeState): Promise<void>;
  /** Coordinate writers sharing a database, for example with the browser Web Locks API. */
  withLock?<T>(operation: () => Promise<T>): Promise<T>;
  close?(): void | Promise<void>;
}

function isReplaceableOrAddressableKind(kind: number): boolean {
  return kind === 0
    || kind === 3
    || (kind >= 10_000 && kind < 20_000)
    || (kind >= 30_000 && kind < 40_000);
}

function cidCacheKey(root: CID | null): string {
  if (!root) return 'null';
  return `${toHex(root.hash)}:${root.key ? toHex(root.key) : ''}`;
}

export class HashtreeRuntimeEventStore implements RuntimeEventStore {
  private readonly events: NostrEventStore;
  private readonly manifestCache = new Map<string, NostrEventManifest>();
  private cachedReader: { rootKey: string; reader: HashtreeNostrEventReader } | null = null;
  private pendingWrite: Promise<unknown> = Promise.resolve();

  constructor(private readonly store: Store, private readonly state: HashtreeRuntimeStateStorage) {
    this.events = new NostrEventStore(store, { manifestCache: this.manifestCache });
  }

  async query(filters: NostrFilter[], options: QueryOptions = {}): Promise<NostrEvent[]> {
    return this.read(async (state) => {
      const reader = this.readerForRoot(state.root);
      const report = await reader.query(filters, options);
      if (!report.complete) {
        const reasons = report.partitions.flatMap((partition) => partition.attempts.map((attempt) => attempt.reason).filter(Boolean));
        throw new Error(`Hashtree event index is unavailable: ${reasons.join('; ')}`);
      }
      return report.events.map(({ event }) => event);
    });
  }

  put(event: NostrEvent): Promise<void> {
    return this.update(async (state) => { state.root = await this.events.add(state.root, event); });
  }

  delete(ids: string[]): Promise<void> {
    if (ids.length === 0) return Promise.resolve();
    return this.update(async (state) => {
      state.root = await this.events.deleteMany(state.root, ids);
    });
  }

  async listPending(): Promise<RuntimeOutboxEntry[]> {
    return this.read(async (state) => {
      if (state.pending.length === 0 || !state.outboxRoot) {
        return [];
      }
      const ids = state.pending.map((entry) => entry.id);
      const stored = await this.events.query(state.outboxRoot, { ids });
      const byId = new Map<string, NostrEvent>();
      for (const event of stored) {
        byId.set(event.id, event);
      }
      const entries: RuntimeOutboxEntry[] = [];
      for (const { id, ...scope } of state.pending) {
        const event = byId.get(id);
        // Replaceable events supersede older pending versions in the same index.
        if (event) entries.push({ event, ...scope });
      }
      return entries;
    });
  }

  putPending(entry: RuntimeOutboxEntry): Promise<void> {
    return this.update(state => this.writePending(state, entry));
  }

  updatePending(id: string, update: (row: RuntimeOutboxEntry | undefined) => RuntimeOutboxEntry | undefined): Promise<void> {
    return this.update(async state => {
      const metadata = state.pending.find(entry => entry.id === id);
      let previous: RuntimeOutboxEntry | undefined;
      if (metadata) {
        const { id: eventId, ...scope } = metadata;
        const event = await this.events.getById(state.outboxRoot, eventId);
        if (event) previous = { event, ...scope };
      }
      const next = update(previous);
      if (next) {
        if (next.event.id !== id) throw new Error('Pending update changed the event ID');
        await this.writePending(state, next);
      } else if (metadata) {
        await this.removePending(state, id);
      }
    });
  }

  deletePending(id: string): Promise<void> {
    return this.update(state => this.removePending(state, id));
  }

  private readerForRoot(root: CID | null): HashtreeNostrEventReader {
    const rootKey = cidCacheKey(root);
    if (this.cachedReader && this.cachedReader.rootKey === rootKey) {
      return this.cachedReader.reader;
    }
    const reader = new HashtreeNostrEventReader({ store: this.store, roots: root });
    this.cachedReader = { rootKey, reader };
    return reader;
  }

  private async removePending(state: HashtreeRuntimeState, id: string): Promise<void> {
    state.outboxRoot = await this.events.delete(state.outboxRoot, id);
    state.pending = state.pending.filter(entry => entry.id !== id);
  }

  private async writePending(state: HashtreeRuntimeState, { event, ...scope }: RuntimeOutboxEntry): Promise<void> {
    if (state.pending.length >= 1_000 && !state.pending.some(({ id }) => id === event.id)) {
      throw new Error('Outbox capacity exhausted');
    }
    const previousRoot = state.outboxRoot;
    const nextRoot = await this.events.add(previousRoot, event);
    state.outboxRoot = nextRoot;

    if (!isReplaceableOrAddressableKind(event.kind)) {
      // Non-replaceable events never supersede other pending entries in outboxRoot.
      state.pending = state.pending.filter(({ id }) => id !== event.id);
      state.pending.push({ id: event.id, ...scope });
      return;
    }

    if (nextRoot === previousRoot) {
      // Root was unchanged: either event.id was already stored or this older replaceable
      // event was rejected. Check only event.id via key-only lookup (no blob decode).
      const present = await this.events.existingIds(nextRoot, [event.id]);
      state.pending = state.pending.filter(({ id }) => id !== event.id);
      if (present.has(event.id)) {
        state.pending.push({ id: event.id, ...scope });
      }
      return;
    }

    state.pending = state.pending.filter(({ id }) => id !== event.id);
    state.pending.push({ id: event.id, ...scope });
    if (state.pending.length > 1) {
      const present = await this.events.existingIds(
        nextRoot,
        state.pending.map((item) => item.id),
      );
      state.pending = state.pending.filter((item) => present.has(item.id));
    }
  }

  async close(): Promise<void> { await this.pendingWrite; await this.state.close?.(); }

  private async read<T>(read: (state: HashtreeRuntimeState) => Promise<T>): Promise<T> {
    await this.pendingWrite;
    // Acquire the exclusive lock only to snapshot the small root pointers;
    // reading immutable content-addressed trees does not require holding the writer lock.
    const state = this.state.withLock
      ? await this.state.withLock(() => this.load())
      : await this.load();
    return read(state);
  }

  private async load(): Promise<HashtreeRuntimeState> {
    return await this.state.load() ?? { root: null, outboxRoot: null, pending: [] };
  }

  private update(change: (state: HashtreeRuntimeState) => Promise<void>): Promise<void> {
    const operation = async () => {
      const state = await this.load();
      await change(state);
      await this.state.save(state);
    };
    const result = this.pendingWrite.then(() => this.state.withLock
      ? this.state.withLock(operation) : operation());
    this.pendingWrite = result.catch(() => undefined);
    return result;
  }
}
