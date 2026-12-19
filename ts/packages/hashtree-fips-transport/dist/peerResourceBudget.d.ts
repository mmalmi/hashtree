/**
 * Bounded per-peer resource allocation for inbound FIPS blob serving & forwarding.
 *
 * Keeps background resource usage for unknown peers tightly bounded while
 * granting higher bandwidth, concurrency, and multihop forwarding priority to:
 * 1. Mutually helpful peers that have delivered SHA-256-verified bytes to us.
 * 2. Paying or credited peers identified via Cashu / peer-credit / app checker.
 *
 * All token buckets refill lazily on demand with a bounded peer table, adding
 * zero background timers or idle CPU wakeups.
 */
import { PeerSharing, type SharingOptions } from '@fips/core';
export type PeerResourceTier = 'baseline' | 'helpful' | 'paying';
export type PayingPeerChecker = (peerId: string) => boolean;
export interface PeerResourcePolicy {
    /** Enforce bounded background limits on inbound FIPS blob serving. */
    enabled?: boolean;
    /** Aggregate limits and host pause signal for the same node's transit and blob uploads. */
    sharing?: SharingOptions;
    /** Max free upload rate to a non-helpful stranger peer (bytes/sec; 0 = unlimited). */
    baselineUploadBytesPerSecond?: number;
    /** Max token-bucket burst for a stranger peer (bytes). */
    baselineBurstBytes?: number;
    /** Max concurrent inbound blob reads per stranger peer. */
    baselineMaxConcurrent?: number;
    /** Whether strangers may trigger multihop forwarding (false = local cache only). */
    baselineAllowForwarding?: boolean;
    /** Aggregate free background upload cap across all stranger peers (bytes/sec; 0 = unlimited). */
    globalBaselineUploadBytesPerSecond?: number;
    /** Max upload rate for mutually helpful peers (bytes/sec; 0 = unlimited). */
    helpfulUploadBytesPerSecond?: number;
    /** Max token-bucket burst for mutually helpful peers (bytes). */
    helpfulBurstBytes?: number;
    /** Max concurrent inbound blob reads per mutually helpful peer. */
    helpfulMaxConcurrent?: number;
    /** Whether mutually helpful peers may use multihop forwarding. */
    helpfulAllowForwarding?: boolean;
    /** Verified bytes a peer must deliver to us before entering the helpful tier. */
    helpfulMinReceivedBytes?: number;
    /** Local service bytes earned per verified byte received. */
    reciprocityMultiplier?: number;
    /** Extra grace bytes above the exact reciprocity multiple. */
    helpfulGraceBytes?: number;
    /** Max upload rate for paying/credited peers (bytes/sec; 0 = unlimited). */
    payingUploadBytesPerSecond?: number;
    /** Max token-bucket burst for paying/credited peers (bytes). */
    payingBurstBytes?: number;
    /** Max concurrent inbound blob reads per paying/credited peer. */
    payingMaxConcurrent?: number;
    /** Whether paying/credited peers may use multihop forwarding. */
    payingAllowForwarding?: boolean;
}
export interface ResolvedPeerResourcePolicy {
    readonly enabled: boolean;
    readonly baselineUploadBytesPerSecond: number;
    readonly baselineBurstBytes: number;
    readonly baselineMaxConcurrent: number;
    readonly baselineAllowForwarding: boolean;
    readonly globalBaselineUploadBytesPerSecond: number;
    readonly helpfulUploadBytesPerSecond: number;
    readonly helpfulBurstBytes: number;
    readonly helpfulMaxConcurrent: number;
    readonly helpfulAllowForwarding: boolean;
    readonly helpfulMinReceivedBytes: number;
    readonly reciprocityMultiplier: number;
    readonly helpfulGraceBytes: number;
    readonly payingUploadBytesPerSecond: number;
    readonly payingBurstBytes: number;
    readonly payingMaxConcurrent: number;
    readonly payingAllowForwarding: boolean;
}
export interface PeerResourceBudgetSnapshot {
    enabled: boolean;
    trackedPeers: number;
    helpfulPeers: number;
    payingPeers: number;
    totalVerifiedReceivedBytes: number;
    totalServedBytes: number;
    baselineThrottled: number;
    concurrencyRejected: number;
    forwardingClamped: number;
}
export interface InboundPeerPermit {
    readonly tier: PeerResourceTier;
    readonly allowForwarding: boolean;
    release(): void;
}
export interface PeerUploadReservation {
    readonly allowed: boolean;
    readonly refund?: (unused: number) => void;
    readonly delayMs: number;
    readonly tier: PeerResourceTier;
}
export declare const DEFAULT_BROWSER_PEER_RESOURCE_POLICY: ResolvedPeerResourcePolicy;
export declare function resolvePeerResourcePolicy(policy?: boolean | PeerResourcePolicy, defaultEnabled?: boolean): ResolvedPeerResourcePolicy;
export declare function normalizeBudgetPeerKey(peer: string): string;
export interface PeerResourceBudgetOptions {
    policy?: boolean | PeerResourcePolicy;
    defaultEnabled?: boolean;
    isPayingPeer?: PayingPeerChecker;
    now?: () => number;
}
export declare class PeerResourceBudget {
    readonly policy: ResolvedPeerResourcePolicy;
    private readonly now;
    private readonly peers;
    readonly sharing: PeerSharing;
    private payingPeerChecker?;
    private totalVerifiedReceivedBytes;
    private totalServedBytes;
    private baselineThrottled;
    private concurrencyRejected;
    private forwardingClamped;
    constructor(options?: PeerResourceBudgetOptions);
    get enabled(): boolean;
    setPayingPeerChecker(checker?: PayingPeerChecker): void;
    recordVerifiedDownload(peerId: string, bytes: number): void;
    classifyPeer(peerId: string): PeerResourceTier;
    priorityForPeer(peerId: string): number;
    allowForwardingForPeer(peerId: string): boolean;
    tryAcquireInbound(peerId: string): InboundPeerPermit | null;
    /**
     * Acquire an inbound serving permit, backpressuring cleanly in a bounded
     * per-peer queue instead of failing legitimate parallel tree reads.
     */
    acquireInbound(peerId: string, signal?: AbortSignal): Promise<InboundPeerPermit | null>;
    private issuePermit;
    private drainEntryWaiters;
    noteForwardingClamped(): void;
    maxChunkBytesFor(peerId: string): number | null;
    reserveUpload(peerId: string, byteLength: number): PeerUploadReservation;
    snapshot(): PeerResourceBudgetSnapshot;
    private globalBaselineBurst;
    private isPaying;
    private isHelpfulEntry;
    private resolveTier;
    private maxConcurrentFor;
    private allowForwardingFor;
    private rateAndBurstFor;
    private getOrCreateEntry;
}
//# sourceMappingURL=peerResourceBudget.d.ts.map