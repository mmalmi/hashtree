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

const MAX_TRACKED_PEERS = 256;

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

export const DEFAULT_BROWSER_PEER_RESOURCE_POLICY: ResolvedPeerResourcePolicy = {
  enabled: true,
  baselineUploadBytesPerSecond: 8 * 1024,
  baselineBurstBytes: 16 * 1024,
  baselineMaxConcurrent: 2,
  baselineAllowForwarding: true,
  globalBaselineUploadBytesPerSecond: 32 * 1024,
  helpfulUploadBytesPerSecond: 0,
  helpfulBurstBytes: 8 * 1024 * 1024,
  helpfulMaxConcurrent: 6,
  helpfulAllowForwarding: true,
  helpfulMinReceivedBytes: 64 * 1024,
  reciprocityMultiplier: 1,
  helpfulGraceBytes: 0,
  payingUploadBytesPerSecond: 0,
  payingBurstBytes: 32 * 1024 * 1024,
  payingMaxConcurrent: 12,
  payingAllowForwarding: true,
};

function clampNonNegInt(value: number | undefined, fallback: number): number {
  if (value === undefined || !Number.isFinite(value) || value < 0) return fallback;
  return Math.floor(value);
}

export function resolvePeerResourcePolicy(
  policy?: boolean | PeerResourcePolicy,
  defaultEnabled = false,
): ResolvedPeerResourcePolicy {
  if (policy === false) {
    return { ...DEFAULT_BROWSER_PEER_RESOURCE_POLICY, enabled: false };
  }
  if (policy === true) {
    return { ...DEFAULT_BROWSER_PEER_RESOURCE_POLICY, enabled: true };
  }
  const input = policy ?? {};
  return {
    enabled: input.enabled ?? defaultEnabled,
    baselineUploadBytesPerSecond: clampNonNegInt(
      input.baselineUploadBytesPerSecond,
      DEFAULT_BROWSER_PEER_RESOURCE_POLICY.baselineUploadBytesPerSecond,
    ),
    baselineBurstBytes: clampNonNegInt(
      input.baselineBurstBytes,
      DEFAULT_BROWSER_PEER_RESOURCE_POLICY.baselineBurstBytes,
    ),
    baselineMaxConcurrent: clampNonNegInt(
      input.baselineMaxConcurrent,
      DEFAULT_BROWSER_PEER_RESOURCE_POLICY.baselineMaxConcurrent,
    ),
    baselineAllowForwarding: input.baselineAllowForwarding
      ?? DEFAULT_BROWSER_PEER_RESOURCE_POLICY.baselineAllowForwarding,
    globalBaselineUploadBytesPerSecond: clampNonNegInt(
      input.globalBaselineUploadBytesPerSecond,
      DEFAULT_BROWSER_PEER_RESOURCE_POLICY.globalBaselineUploadBytesPerSecond,
    ),
    helpfulUploadBytesPerSecond: clampNonNegInt(
      input.helpfulUploadBytesPerSecond,
      DEFAULT_BROWSER_PEER_RESOURCE_POLICY.helpfulUploadBytesPerSecond,
    ),
    helpfulBurstBytes: clampNonNegInt(
      input.helpfulBurstBytes,
      DEFAULT_BROWSER_PEER_RESOURCE_POLICY.helpfulBurstBytes,
    ),
    helpfulMaxConcurrent: clampNonNegInt(
      input.helpfulMaxConcurrent,
      DEFAULT_BROWSER_PEER_RESOURCE_POLICY.helpfulMaxConcurrent,
    ),
    helpfulAllowForwarding: input.helpfulAllowForwarding
      ?? DEFAULT_BROWSER_PEER_RESOURCE_POLICY.helpfulAllowForwarding,
    helpfulMinReceivedBytes: clampNonNegInt(
      input.helpfulMinReceivedBytes,
      DEFAULT_BROWSER_PEER_RESOURCE_POLICY.helpfulMinReceivedBytes,
    ),
    reciprocityMultiplier: Math.max(
      1,
      clampNonNegInt(input.reciprocityMultiplier, DEFAULT_BROWSER_PEER_RESOURCE_POLICY.reciprocityMultiplier),
    ),
    helpfulGraceBytes: clampNonNegInt(
      input.helpfulGraceBytes,
      DEFAULT_BROWSER_PEER_RESOURCE_POLICY.helpfulGraceBytes,
    ),
    payingUploadBytesPerSecond: clampNonNegInt(
      input.payingUploadBytesPerSecond,
      DEFAULT_BROWSER_PEER_RESOURCE_POLICY.payingUploadBytesPerSecond,
    ),
    payingBurstBytes: clampNonNegInt(
      input.payingBurstBytes,
      DEFAULT_BROWSER_PEER_RESOURCE_POLICY.payingBurstBytes,
    ),
    payingMaxConcurrent: clampNonNegInt(
      input.payingMaxConcurrent,
      DEFAULT_BROWSER_PEER_RESOURCE_POLICY.payingMaxConcurrent,
    ),
    payingAllowForwarding: input.payingAllowForwarding
      ?? DEFAULT_BROWSER_PEER_RESOURCE_POLICY.payingAllowForwarding,
  };
}

function tierRank(tier: PeerResourceTier): number {
  if (tier === 'paying') return 2;
  if (tier === 'helpful') return 1;
  return 0;
}

export function normalizeBudgetPeerKey(peer: string): string {
  const trimmed = peer.trim().toLowerCase();
  if (trimmed.length === 66 && (trimmed.startsWith('02') || trimmed.startsWith('03'))) {
    return trimmed.slice(2);
  }
  return trimmed;
}

class LazyTokenBucket {
  tokens: number;
  lastRefillMs: number;

  constructor(initialBurst: number, nowMs: number) {
    this.tokens = initialBurst;
    this.lastRefillMs = nowMs;
  }

  refill(rateBytesPerSec: number, burstBytes: number, nowMs: number): void {
    const cap = Math.max(1, rateBytesPerSec, burstBytes);
    const elapsedMs = Math.max(0, nowMs - this.lastRefillMs);
    this.lastRefillMs = nowMs;
    if (elapsedMs > 0) {
      this.tokens = Math.min(cap, this.tokens + (elapsedMs * rateBytesPerSec) / 1000);
    }
  }

  delayFor(rateBytesPerSec: number, burstBytes: number, byteLength: number, nowMs: number): number {
    if (rateBytesPerSec <= 0 || byteLength <= 0) return 0;
    this.refill(rateBytesPerSec, burstBytes, nowMs);
    if (this.tokens >= byteLength) return 0;
    const missing = byteLength - this.tokens;
    return Math.max(4, Math.ceil((missing / rateBytesPerSec) * 1000));
  }

  consume(byteLength: number): void {
    this.tokens = Math.max(0, this.tokens - byteLength);
  }

  refund(rateBytesPerSec: number, burstBytes: number, byteLength: number, nowMs: number): void {
    if (rateBytesPerSec <= 0 || byteLength <= 0) return;
    this.refill(rateBytesPerSec, burstBytes, nowMs);
    const cap = Math.max(1, rateBytesPerSec, burstBytes);
    this.tokens = Math.min(cap, this.tokens + byteLength);
  }
}

interface PeerLedgerEntry {
  peerId: string;
  receivedBytes: number;
  servedBytes: number;
  inFlight: number;
  waiters: Array<() => void>;
  lastSeenMs: number;
  lastTier: PeerResourceTier;
  bucket: LazyTokenBucket;
}

export interface PeerResourceBudgetOptions {
  policy?: boolean | PeerResourcePolicy;
  defaultEnabled?: boolean;
  isPayingPeer?: PayingPeerChecker;
  now?: () => number;
}

export class PeerResourceBudget {
  readonly policy: ResolvedPeerResourcePolicy;
  private readonly now: () => number;
  private readonly peers = new Map<string, PeerLedgerEntry>();
  readonly sharing: PeerSharing;
  private payingPeerChecker?: PayingPeerChecker;
  private totalVerifiedReceivedBytes = 0;
  private totalServedBytes = 0;
  private baselineThrottled = 0;
  private concurrencyRejected = 0;
  private forwardingClamped = 0;

  constructor(options: PeerResourceBudgetOptions = {}) {
    this.policy = resolvePeerResourcePolicy(options.policy, options.defaultEnabled ?? false);
    this.now = options.now ?? (() => performance.now());
    this.payingPeerChecker = options.isPayingPeer;
    const limits = typeof options.policy === 'object' ? options.policy.sharing : undefined;
    const ceiling = limits?.bytesPerSecond ?? 16 * 1024 * 1024;
    this.sharing = new PeerSharing({
      freePeerRate: this.policy.baselineUploadBytesPerSecond || ceiling,
      freePeerBurst: this.policy.baselineUploadBytesPerSecond ? this.policy.baselineBurstBytes : ceiling,
      freeTotalRate: this.policy.globalBaselineUploadBytesPerSecond || ceiling,
      freeTotalBurst: this.policy.globalBaselineUploadBytesPerSecond ? this.globalBaselineBurst() : ceiling,
      ...limits, now: options.now ?? limits?.now,
    });
  }

  get enabled(): boolean {
    return this.policy.enabled;
  }

  setPayingPeerChecker(checker?: PayingPeerChecker): void {
    this.payingPeerChecker = checker;
  }

  recordVerifiedDownload(peerId: string, bytes: number): void {
    if (!peerId || !Number.isSafeInteger(bytes) || bytes <= 0) return;
    const nowMs = this.now();
    this.totalVerifiedReceivedBytes += bytes;
    const entry = this.getOrCreateEntry(peerId, 'baseline', nowMs);
    if (!entry) return;
    const first = entry.receivedBytes === 0;
    entry.receivedBytes += bytes;
    this.sharing.recordContribution(entry.peerId, bytes * this.policy.reciprocityMultiplier
      + (first ? this.policy.helpfulGraceBytes : 0));
    entry.lastSeenMs = nowMs;
    if (this.isHelpfulEntry(entry) && tierRank(entry.lastTier) < tierRank('helpful')) {
      const [, burst] = this.rateAndBurstFor('helpful');
      entry.bucket.tokens = Math.max(entry.bucket.tokens, burst);
      entry.bucket.lastRefillMs = nowMs;
      entry.lastTier = 'helpful';
      this.drainEntryWaiters(entry);
    }
  }

  classifyPeer(peerId: string): PeerResourceTier {
    if (!peerId) return 'baseline';
    const key = normalizeBudgetPeerKey(peerId);
    if (this.isPaying(peerId, key)) return 'paying';
    const entry = this.peers.get(key);
    if (!entry) return 'baseline';
    return this.isHelpfulEntry(entry) ? 'helpful' : 'baseline';
  }

  priorityForPeer(peerId: string): number {
    return tierRank(this.classifyPeer(peerId));
  }

  allowForwardingForPeer(peerId: string): boolean {
    if (!this.policy.enabled) return true;
    return this.allowForwardingFor(this.classifyPeer(peerId));
  }

  tryAcquireInbound(peerId: string): InboundPeerPermit | null {
    const tier = this.classifyPeer(peerId);
    if (!this.policy.enabled) {
      return { tier, allowForwarding: true, release: () => undefined };
    }
    const nowMs = this.now();
    const entry = this.getOrCreateEntry(peerId, tier, nowMs);
    if (!entry) return null;
    entry.lastSeenMs = nowMs;
    const resolvedTier = this.resolveTier(peerId, entry);
    if (tierRank(resolvedTier) > tierRank(entry.lastTier)) {
      const [, burst] = this.rateAndBurstFor(resolvedTier);
      entry.bucket.tokens = Math.max(entry.bucket.tokens, burst);
      entry.bucket.lastRefillMs = nowMs;
    }
    entry.lastTier = resolvedTier;
    const maxConcurrent = this.maxConcurrentFor(resolvedTier);
    if (maxConcurrent === 0 || entry.inFlight >= maxConcurrent) {
      this.concurrencyRejected += 1;
      return null;
    }
    return this.issuePermit(entry, resolvedTier);
  }

  /**
   * Acquire an inbound serving permit, backpressuring cleanly in a bounded
   * per-peer queue instead of failing legitimate parallel tree reads.
   */
  acquireInbound(peerId: string, signal?: AbortSignal): Promise<InboundPeerPermit | null> {
    if (signal?.aborted) return Promise.resolve(null);
    const tier = this.classifyPeer(peerId);
    if (!this.policy.enabled) {
      return Promise.resolve({ tier, allowForwarding: true, release: () => undefined });
    }
    const nowMs = this.now();
    const entry = this.getOrCreateEntry(peerId, tier, nowMs);
    if (!entry) return Promise.resolve(null);
    entry.lastSeenMs = nowMs;
    const resolvedTier = this.resolveTier(peerId, entry);
    if (tierRank(resolvedTier) > tierRank(entry.lastTier)) {
      const [, burst] = this.rateAndBurstFor(resolvedTier);
      entry.bucket.tokens = Math.max(entry.bucket.tokens, burst);
      entry.bucket.lastRefillMs = nowMs;
    }
    entry.lastTier = resolvedTier;
    const maxConcurrent = this.maxConcurrentFor(resolvedTier);
    if (maxConcurrent === 0) {
      this.concurrencyRejected += 1;
      return Promise.resolve(null);
    }
    if (entry.inFlight < maxConcurrent) {
      return Promise.resolve(this.issuePermit(entry, resolvedTier));
    }
    const maxQueued = Math.max(16, maxConcurrent * 8);
    if (entry.waiters.length >= maxQueued) {
      this.concurrencyRejected += 1;
      return Promise.resolve(null);
    }
    return new Promise<InboundPeerPermit | null>((resolve) => {
      let settled = false;
      const cleanup = () => {
        signal?.removeEventListener('abort', onAbort);
      };
      const onAbort = () => {
        if (settled) return;
        settled = true;
        const idx = entry.waiters.indexOf(wake);
        if (idx >= 0) entry.waiters.splice(idx, 1);
        cleanup();
        resolve(null);
      };
      const wake = () => {
        if (settled) return;
        settled = true;
        cleanup();
        if (signal?.aborted) {
          this.drainEntryWaiters(entry);
          resolve(null);
          return;
        }
        const currentTier = this.resolveTier(peerId, entry);
        entry.lastTier = currentTier;
        entry.lastSeenMs = this.now();
        resolve(this.issuePermit(entry, currentTier));
      };
      signal?.addEventListener('abort', onAbort, { once: true });
      entry.waiters.push(wake);
    });
  }

  private issuePermit(entry: PeerLedgerEntry, tier: PeerResourceTier): InboundPeerPermit {
    entry.inFlight += 1;
    let released = false;
    return {
      tier,
      allowForwarding: this.allowForwardingFor(tier),
      release: () => {
        if (released) return;
        released = true;
        entry.inFlight = Math.max(0, entry.inFlight - 1);
        this.drainEntryWaiters(entry);
      },
    };
  }

  private drainEntryWaiters(entry: PeerLedgerEntry): void {
    const maxConcurrent = this.maxConcurrentFor(entry.lastTier);
    while (entry.inFlight < maxConcurrent && entry.waiters.length > 0) {
      const next = entry.waiters.shift();
      next?.();
    }
  }

  noteForwardingClamped(): void {
    this.forwardingClamped += 1;
  }

  maxChunkBytesFor(peerId: string): number | null {
    if (!this.policy.enabled) return null;
    const tier = this.classifyPeer(peerId);
    const [rate, burst] = this.rateAndBurstFor(tier);
    let cap: number | null = rate > 0 ? Math.max(1024, Math.min(rate, burst || rate)) : null;
    if (tier === 'baseline' && this.policy.globalBaselineUploadBytesPerSecond > 0) {
      const globalCap = Math.max(
        1024,
        Math.min(this.policy.globalBaselineUploadBytesPerSecond, this.globalBaselineBurst()),
      );
      cap = cap === null ? globalCap : Math.min(cap, globalCap);
    }
    return Math.min(cap ?? Infinity, this.sharing.chunkLimit(normalizeBudgetPeerKey(peerId), tier === 'paying'));
  }

  reserveUpload(peerId: string, byteLength: number): PeerUploadReservation {
    const tier = this.classifyPeer(peerId);
    if (!this.policy.enabled || byteLength <= 0) {
      return { allowed: true, delayMs: 0, tier };
    }
    const nowMs = this.now();
    const entry = this.getOrCreateEntry(peerId, tier, nowMs);
    if (!entry) return { allowed: false, delayMs: Infinity, tier };
    entry.lastSeenMs = nowMs;
    const resolvedTier = this.resolveTier(peerId, entry);
    const [rate, burst] = this.rateAndBurstFor(resolvedTier);
    if (tierRank(resolvedTier) > tierRank(entry.lastTier)) {
      entry.bucket.tokens = Math.max(entry.bucket.tokens, burst);
      entry.bucket.lastRefillMs = nowMs;
    }
    entry.lastTier = resolvedTier;

    // Explicit per-tier ceilings remain optional. The shared ledger owns free
    // limits and the balance, including concurrent transit from this neighbor.
    if (resolvedTier !== 'baseline' && rate > 0) {
      const delayMs = entry.bucket.delayFor(rate, burst, byteLength, nowMs);
      if (delayMs) return { allowed: false, delayMs, tier: resolvedTier };
    }
    const charge = this.sharing.reserve(entry.peerId, byteLength, resolvedTier === 'paying', true);
    if (charge.delayMs) {
      if (resolvedTier === 'baseline') this.baselineThrottled += 1;
      return { allowed: false, delayMs: charge.delayMs, tier: resolvedTier };
    }
    const capped = resolvedTier !== 'baseline' && rate > 0;
    if (capped) entry.bucket.consume(byteLength);
    entry.servedBytes += byteLength;
    this.totalServedBytes += byteLength;
    let refunded = false;
    return {
      allowed: true, delayMs: 0, tier: resolvedTier,
      refund: unused => {
        if (refunded || !Number.isSafeInteger(unused) || unused <= 0 || unused > byteLength) return;
        refunded = true;
        charge.refund?.(unused);
        if (capped) entry.bucket.refund(rate, burst, unused, this.now());
        entry.servedBytes -= unused;
        this.totalServedBytes -= unused;
      },
    };
  }

  snapshot(): PeerResourceBudgetSnapshot {
    let helpfulPeers = 0;
    let payingPeers = 0;
    for (const [key, entry] of this.peers) {
      if (this.isPaying(entry.peerId, key)) {
        payingPeers += 1;
      } else if (this.isHelpfulEntry(entry)) {
        helpfulPeers += 1;
      }
    }
    return {
      enabled: this.policy.enabled,
      trackedPeers: this.peers.size,
      helpfulPeers,
      payingPeers,
      totalVerifiedReceivedBytes: this.totalVerifiedReceivedBytes,
      totalServedBytes: this.totalServedBytes,
      baselineThrottled: this.baselineThrottled,
      concurrencyRejected: this.concurrencyRejected,
      forwardingClamped: this.forwardingClamped,
    };
  }

  private globalBaselineBurst(): number {
    return Math.max(
      this.policy.globalBaselineUploadBytesPerSecond * 2,
      this.policy.baselineBurstBytes,
    );
  }

  private isPaying(peerId: string, key: string): boolean {
    if (!this.payingPeerChecker) return false;
    try {
      return this.payingPeerChecker(peerId) || (key !== peerId && this.payingPeerChecker(key));
    } catch {
      return false;
    }
  }

  private isHelpfulEntry(entry: PeerLedgerEntry): boolean {
    const minReceived = Math.max(1, this.policy.helpfulMinReceivedBytes);
    if (entry.receivedBytes < minReceived) return false;
    return this.sharing.balance(entry.peerId) > 0;
  }

  private resolveTier(peerId: string, entry: PeerLedgerEntry): PeerResourceTier {
    const key = normalizeBudgetPeerKey(peerId);
    if (this.isPaying(peerId, key)) return 'paying';
    return this.isHelpfulEntry(entry) ? 'helpful' : 'baseline';
  }

  private maxConcurrentFor(tier: PeerResourceTier): number {
    if (tier === 'paying') return this.policy.payingMaxConcurrent;
    if (tier === 'helpful') return this.policy.helpfulMaxConcurrent;
    return this.policy.baselineMaxConcurrent;
  }

  private allowForwardingFor(tier: PeerResourceTier): boolean {
    if (tier === 'paying') return this.policy.payingAllowForwarding;
    if (tier === 'helpful') return this.policy.helpfulAllowForwarding;
    return this.policy.baselineAllowForwarding;
  }

  private rateAndBurstFor(tier: PeerResourceTier): readonly [number, number] {
    if (tier === 'paying') {
      return [this.policy.payingUploadBytesPerSecond, this.policy.payingBurstBytes];
    }
    if (tier === 'helpful') {
      return [this.policy.helpfulUploadBytesPerSecond, this.policy.helpfulBurstBytes];
    }
    return [this.policy.baselineUploadBytesPerSecond, this.policy.baselineBurstBytes];
  }

  private getOrCreateEntry(peerId: string, initialTier: PeerResourceTier, nowMs: number): PeerLedgerEntry | undefined {
    const key = normalizeBudgetPeerKey(peerId);
    const existing = this.peers.get(key);
    if (existing) return existing;
    if (this.peers.size >= MAX_TRACKED_PEERS) {
      let victimKey: string | undefined;
      let oldestSeen = Number.POSITIVE_INFINITY;
      for (const [candidateKey, candidate] of this.peers) {
        if (candidate.inFlight === 0 && candidate.waiters.length === 0 && candidate.lastSeenMs < oldestSeen) {
          oldestSeen = candidate.lastSeenMs;
          victimKey = candidateKey;
        }
      }
      if (victimKey === undefined) return;
      this.peers.delete(victimKey);
    }
    const [, initialBurst] = this.rateAndBurstFor(initialTier);
    const entry: PeerLedgerEntry = {
      peerId: key,
      receivedBytes: 0,
      servedBytes: 0,
      inFlight: 0,
      waiters: [],
      lastSeenMs: nowMs,
      lastTier: initialTier,
      bucket: new LazyTokenBucket(initialBurst, nowMs),
    };
    this.peers.set(key, entry);
    return entry;
  }
}
