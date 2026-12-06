export const TRANSPORT_KINDS = ['relay', 'blossom', 'webrtc', 'bluetooth'] as const;

export type TransportKind = (typeof TRANSPORT_KINDS)[number];

export interface TransportUsageTotals {
  bytesSent: number;
  bytesReceived: number;
  updatedAt: number;
}

export type TransportUsageMap = Record<TransportKind, TransportUsageTotals>;

export interface TransportUsageState {
  session: TransportUsageMap;
  lifetime: TransportUsageMap;
}

export interface RelayBandwidthServerUsage {
  url: string;
  bytesSent: number;
  bytesReceived: number;
}

export interface RelayBandwidthState {
  totalBytesSent: number;
  totalBytesReceived: number;
  updatedAt: number;
  relays: RelayBandwidthServerUsage[];
}

export interface TransportUsageStorageLike {
  getItem(key: string): string | null;
  setItem(key: string, value: string): void;
  removeItem(key: string): void;
}

export interface PeerUsageSample {
  id: string;
  transport: string;
  bytesSent: number;
  bytesReceived: number;
}

export interface TransportUsageSourceEntry {
  sourceKey: string;
  transport: TransportKind;
  bytesSent: number;
  bytesReceived: number;
}

interface PersistedSourceSnapshot {
  transport: TransportKind;
  bytesSent: number;
  bytesReceived: number;
  updatedAt: number;
}

interface PersistedTransportUsageState {
  version: 1;
  lifetime: TransportUsageMap;
  sources: Record<string, PersistedSourceSnapshot>;
}

export const DEFAULT_TRANSPORT_USAGE_STORAGE_KEY = 'htree:transport-usage:v1';
export const DEFAULT_SOURCE_REFRESH_INTERVAL_MS = 60 * 60 * 1000;
const SOURCE_SNAPSHOT_TTL_MS = 14 * 24 * 60 * 60 * 1000;

export interface TransportUsageLedgerOptions {
  storageKey?: string;
  sourceRefreshIntervalMs?: number;
  skipZeroInitialSample?: boolean;
}

export const DEFAULT_RELAY_BANDWIDTH: RelayBandwidthState = {
  totalBytesSent: 0,
  totalBytesReceived: 0,
  updatedAt: 0,
  relays: [],
};

export function createEmptyTransportUsageMap(): TransportUsageMap {
  return {
    relay: { bytesSent: 0, bytesReceived: 0, updatedAt: 0 },
    blossom: { bytesSent: 0, bytesReceived: 0, updatedAt: 0 },
    webrtc: { bytesSent: 0, bytesReceived: 0, updatedAt: 0 },
    bluetooth: { bytesSent: 0, bytesReceived: 0, updatedAt: 0 },
  };
}

function cloneTransportUsageMap(map: TransportUsageMap): TransportUsageMap {
  return {
    relay: { ...map.relay },
    blossom: { ...map.blossom },
    webrtc: { ...map.webrtc },
    bluetooth: { ...map.bluetooth },
  };
}

function normalizeTotals(value: unknown): TransportUsageTotals {
  if (!value || typeof value !== 'object') {
    return { bytesSent: 0, bytesReceived: 0, updatedAt: 0 };
  }
  const candidate = value as Partial<TransportUsageTotals>;
  return {
    bytesSent: typeof candidate.bytesSent === 'number' && candidate.bytesSent >= 0 ? candidate.bytesSent : 0,
    bytesReceived: typeof candidate.bytesReceived === 'number' && candidate.bytesReceived >= 0 ? candidate.bytesReceived : 0,
    updatedAt: typeof candidate.updatedAt === 'number' && candidate.updatedAt >= 0 ? candidate.updatedAt : 0,
  };
}

function normalizePersistedState(value: unknown): PersistedTransportUsageState {
  if (!value || typeof value !== 'object') {
    return {
      version: 1,
      lifetime: createEmptyTransportUsageMap(),
      sources: {},
    };
  }

  const candidate = value as Partial<PersistedTransportUsageState>;
  const lifetimeRecord = candidate.lifetime as Partial<Record<TransportKind, unknown>> | undefined;
  const sourceRecord = candidate.sources && typeof candidate.sources === 'object'
    ? candidate.sources as Record<string, PersistedSourceSnapshot>
    : {};

  const lifetime = createEmptyTransportUsageMap();
  for (const transport of TRANSPORT_KINDS) {
    lifetime[transport] = normalizeTotals(lifetimeRecord?.[transport]);
  }

  const sources: Record<string, PersistedSourceSnapshot> = {};
  for (const [sourceKey, snapshot] of Object.entries(sourceRecord)) {
    if (!snapshot || typeof snapshot !== 'object') continue;
    const transport = TRANSPORT_KINDS.includes(snapshot.transport)
      ? snapshot.transport
      : 'relay';
    sources[sourceKey] = {
      transport,
      bytesSent: typeof snapshot.bytesSent === 'number' && snapshot.bytesSent >= 0 ? snapshot.bytesSent : 0,
      bytesReceived: typeof snapshot.bytesReceived === 'number' && snapshot.bytesReceived >= 0 ? snapshot.bytesReceived : 0,
      updatedAt: typeof snapshot.updatedAt === 'number' && snapshot.updatedAt >= 0 ? snapshot.updatedAt : 0,
    };
  }

  return {
    version: 1,
    lifetime,
    sources,
  };
}

export function getDefaultTransportUsageStorage(): TransportUsageStorageLike | null {
  try {
    if (typeof localStorage === 'undefined') return null;
    return localStorage;
  } catch {
    return null;
  }
}

function applyDelta(
  usage: TransportUsageMap,
  transport: TransportKind,
  bytesSent: number,
  bytesReceived: number,
  updatedAt: number,
): void {
  if (bytesSent <= 0 && bytesReceived <= 0) return;
  const current = usage[transport];
  usage[transport] = {
    bytesSent: current.bytesSent + bytesSent,
    bytesReceived: current.bytesReceived + bytesReceived,
    updatedAt: Math.max(current.updatedAt, updatedAt),
  };
}

function computePersistentDelta(
  previous: PersistedSourceSnapshot | undefined,
  transport: TransportKind,
  bytesSent: number,
  bytesReceived: number,
): { bytesSent: number; bytesReceived: number } {
  if (!previous || previous.transport !== transport) {
    return { bytesSent, bytesReceived };
  }

  if (bytesSent < previous.bytesSent || bytesReceived < previous.bytesReceived) {
    return { bytesSent, bytesReceived };
  }

  return {
    bytesSent: Math.max(0, bytesSent - previous.bytesSent),
    bytesReceived: Math.max(0, bytesReceived - previous.bytesReceived),
  };
}

function computeRuntimeDelta(
  previous: PersistedSourceSnapshot | undefined,
  transport: TransportKind,
  bytesSent: number,
  bytesReceived: number,
): { bytesSent: number; bytesReceived: number } {
  if (!previous || previous.transport !== transport) {
    return { bytesSent: 0, bytesReceived: 0 };
  }

  if (bytesSent < previous.bytesSent || bytesReceived < previous.bytesReceived) {
    return { bytesSent, bytesReceived };
  }

  return {
    bytesSent: Math.max(0, bytesSent - previous.bytesSent),
    bytesReceived: Math.max(0, bytesReceived - previous.bytesReceived),
  };
}

function sumUsageMap(map: TransportUsageMap): TransportUsageTotals {
  return TRANSPORT_KINDS.reduce<TransportUsageTotals>((totals, transport) => ({
    bytesSent: totals.bytesSent + map[transport].bytesSent,
    bytesReceived: totals.bytesReceived + map[transport].bytesReceived,
    updatedAt: Math.max(totals.updatedAt, map[transport].updatedAt),
  }), { bytesSent: 0, bytesReceived: 0, updatedAt: 0 });
}

export function classifyPeerTransport(transport: string): TransportKind {
  return transport === 'bluetooth' ? 'bluetooth' : 'webrtc';
}

export class TransportUsageLedger {
  private readonly storage: TransportUsageStorageLike | null;
  private readonly storageKey: string;
  private readonly sourceRefreshIntervalMs: number;
  private readonly skipZeroInitialSample: boolean;
  private persisted: PersistedTransportUsageState;
  private readonly runtimeSession = createEmptyTransportUsageMap();
  private readonly runtimeSources = new Map<string, PersistedSourceSnapshot>();
  /** Bumped whenever a recorded sample or clear changes the ledger. */
  revision = 0;

  constructor(
    storage: TransportUsageStorageLike | null = getDefaultTransportUsageStorage(),
    optionsOrKey: string | TransportUsageLedgerOptions = DEFAULT_TRANSPORT_USAGE_STORAGE_KEY,
  ) {
    const opts: TransportUsageLedgerOptions = typeof optionsOrKey === 'string'
      ? { storageKey: optionsOrKey }
      : optionsOrKey;
    this.storage = storage;
    this.storageKey = opts.storageKey ?? DEFAULT_TRANSPORT_USAGE_STORAGE_KEY;
    this.sourceRefreshIntervalMs = opts.sourceRefreshIntervalMs ?? DEFAULT_SOURCE_REFRESH_INTERVAL_MS;
    this.skipZeroInitialSample = opts.skipZeroInitialSample ?? false;
    this.persisted = this.read();
  }

  private read(): PersistedTransportUsageState {
    if (!this.storage) {
      return {
        version: 1,
        lifetime: createEmptyTransportUsageMap(),
        sources: {},
      };
    }

    try {
      const raw = this.storage.getItem(this.storageKey);
      if (!raw) {
        return {
          version: 1,
          lifetime: createEmptyTransportUsageMap(),
          sources: {},
        };
      }
      return normalizePersistedState(JSON.parse(raw));
    } catch {
      return {
        version: 1,
        lifetime: createEmptyTransportUsageMap(),
        sources: {},
      };
    }
  }

  private write(): void {
    if (!this.storage) return;
    try {
      this.storage.setItem(this.storageKey, JSON.stringify(this.persisted));
    } catch {
      // Ignore persistence failures.
    }
  }

  private prune(now: number): void {
    for (const [sourceKey, snapshot] of Object.entries(this.persisted.sources)) {
      if (now - snapshot.updatedAt > SOURCE_SNAPSHOT_TTL_MS) {
        delete this.persisted.sources[sourceKey];
      }
    }
  }

  snapshot(): TransportUsageState {
    return {
      session: cloneTransportUsageMap(this.runtimeSession),
      lifetime: cloneTransportUsageMap(this.persisted.lifetime),
    };
  }

  clearLifetime(): void {
    this.revision += 1;
    this.persisted = {
      version: 1,
      lifetime: createEmptyTransportUsageMap(),
      sources: {},
    };
    this.runtimeSources.clear();
    for (const transport of TRANSPORT_KINDS) {
      this.runtimeSession[transport] = { bytesSent: 0, bytesReceived: 0, updatedAt: 0 };
    }
    if (this.storage) {
      try {
        this.storage.removeItem(this.storageKey);
      } catch {
        // Ignore persistence failures.
      }
    }
  }

  private recordSourceInternal(
    sourceKey: string,
    transport: TransportKind,
    bytesSent: number,
    bytesReceived: number,
    updatedAt: number,
    persist: boolean,
  ): boolean {
    const normalizedSent = Math.max(0, Math.floor(bytesSent));
    const normalizedReceived = Math.max(0, Math.floor(bytesReceived));
    const persistedPrevious = this.persisted.sources[sourceKey];
    const runtimePrevious = this.runtimeSources.get(sourceKey);

    // Skip persisting unseen zero-byte idle peers when configured.
    if (
      this.skipZeroInitialSample
      && !persistedPrevious
      && normalizedSent === 0
      && normalizedReceived === 0
    ) {
      if (!runtimePrevious || runtimePrevious.transport !== transport) {
        this.runtimeSources.set(sourceKey, {
          transport,
          bytesSent: 0,
          bytesReceived: 0,
          updatedAt,
        });
      } else {
        runtimePrevious.updatedAt = updatedAt;
      }
      return false;
    }

    // Unchanged source with zero delta: avoid rewriting storage on idle poll ticks
    // until the retention refresh interval (if finite) elapses.
    if (
      persistedPrevious
      && runtimePrevious
      && persistedPrevious.transport === transport
      && runtimePrevious.transport === transport
      && persistedPrevious.bytesSent === normalizedSent
      && persistedPrevious.bytesReceived === normalizedReceived
      && runtimePrevious.bytesSent === normalizedSent
      && runtimePrevious.bytesReceived === normalizedReceived
      && updatedAt - persistedPrevious.updatedAt < this.sourceRefreshIntervalMs
    ) {
      if (!Number.isFinite(this.sourceRefreshIntervalMs)) {
        persistedPrevious.updatedAt = updatedAt;
      }
      runtimePrevious.updatedAt = updatedAt;
      return false;
    }

    this.revision += 1;
    const lifetimeDelta = computePersistentDelta(
      persistedPrevious,
      transport,
      normalizedSent,
      normalizedReceived,
    );
    const runtimeDelta = computeRuntimeDelta(
      runtimePrevious,
      transport,
      normalizedSent,
      normalizedReceived,
    );

    applyDelta(this.persisted.lifetime, transport, lifetimeDelta.bytesSent, lifetimeDelta.bytesReceived, updatedAt);
    applyDelta(this.runtimeSession, transport, runtimeDelta.bytesSent, runtimeDelta.bytesReceived, updatedAt);

    const nextSnapshot: PersistedSourceSnapshot = {
      transport,
      bytesSent: normalizedSent,
      bytesReceived: normalizedReceived,
      updatedAt,
    };
    this.persisted.sources[sourceKey] = nextSnapshot;
    this.runtimeSources.set(sourceKey, { ...nextSnapshot });
    if (persist) {
      this.prune(updatedAt);
      this.write();
    }
    return true;
  }

  recordSource(
    sourceKey: string,
    transport: TransportKind,
    bytesSent: number,
    bytesReceived: number,
    updatedAt = Date.now(),
  ): TransportUsageState {
    this.recordSourceInternal(sourceKey, transport, bytesSent, bytesReceived, updatedAt, true);
    return this.snapshot();
  }

  recordSources(
    entries: readonly TransportUsageSourceEntry[],
    updatedAt = Date.now(),
  ): boolean {
    let changed = false;
    for (const entry of entries) {
      if (this.recordSourceInternal(entry.sourceKey, entry.transport, entry.bytesSent, entry.bytesReceived, updatedAt, false)) {
        changed = true;
      }
    }
    if (changed) {
      this.prune(updatedAt);
      this.write();
    }
    return changed;
  }
}

export function getTransportUsageTotals(state: TransportUsageState): {
  session: TransportUsageTotals;
  lifetime: TransportUsageTotals;
} {
  return {
    session: sumUsageMap(state.session),
    lifetime: sumUsageMap(state.lifetime),
  };
}
