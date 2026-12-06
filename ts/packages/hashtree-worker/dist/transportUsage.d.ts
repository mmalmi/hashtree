export declare const TRANSPORT_KINDS: readonly ["relay", "blossom", "webrtc", "bluetooth"];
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
export declare const DEFAULT_TRANSPORT_USAGE_STORAGE_KEY = "htree:transport-usage:v1";
export declare const DEFAULT_SOURCE_REFRESH_INTERVAL_MS: number;
export interface TransportUsageLedgerOptions {
    storageKey?: string;
    sourceRefreshIntervalMs?: number;
    skipZeroInitialSample?: boolean;
}
export declare const DEFAULT_RELAY_BANDWIDTH: RelayBandwidthState;
export declare function createEmptyTransportUsageMap(): TransportUsageMap;
export declare function getDefaultTransportUsageStorage(): TransportUsageStorageLike | null;
export declare function classifyPeerTransport(transport: string): TransportKind;
export declare class TransportUsageLedger {
    private readonly storage;
    private readonly storageKey;
    private readonly sourceRefreshIntervalMs;
    private readonly skipZeroInitialSample;
    private persisted;
    private readonly runtimeSession;
    private readonly runtimeSources;
    /** Bumped whenever a recorded sample or clear changes the ledger. */
    revision: number;
    constructor(storage?: TransportUsageStorageLike | null, optionsOrKey?: string | TransportUsageLedgerOptions);
    private read;
    private write;
    private prune;
    snapshot(): TransportUsageState;
    clearLifetime(): void;
    private recordSourceInternal;
    recordSource(sourceKey: string, transport: TransportKind, bytesSent: number, bytesReceived: number, updatedAt?: number): TransportUsageState;
    recordSources(entries: readonly TransportUsageSourceEntry[], updatedAt?: number): boolean;
}
export declare function getTransportUsageTotals(state: TransportUsageState): {
    session: TransportUsageTotals;
    lifetime: TransportUsageTotals;
};
//# sourceMappingURL=transportUsage.d.ts.map