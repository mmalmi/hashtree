/**
 * Blossom content-addressed store
 * Uses Blossom protocol for remote blob storage
 */

import { StoreWithMeta, Hash, toHex, hashEquals } from '../types.js';
import { sha256 } from '../hash.js';
import {
  BLOB_MAX_BYTES,
  BLOB_NO_RESULT,
  blobData,
  markVerifiedBlobData,
  type BlobReply,
  type BlobRequest,
  type BlobRoute,
  type BlobRouteContext,
} from '../blob-route.js';

/**
 * Blossom server configuration
 */
export interface BlossomServer {
  url: string;
  /** Whether this server accepts reads (defaults to true) */
  read?: boolean;
  /** Whether this server accepts writes */
  write?: boolean;
  /** Prefer POST /blob/batch over raw /{hash}.bin reads for browser clients. */
  preferBatchReads?: boolean;
}

/**
 * Blossom auth event (NIP-98 style)
 */
export interface BlossomAuthEvent {
  kind: number;
  created_at: number;
  content: string;
  tags: string[][];
  pubkey: string;
  id: string;
  sig: string;
}

/**
 * Signer function for Blossom auth
 */
export type BlossomSigner = (event: {
  kind: 24242;
  created_at: number;
  content: string;
  tags: string[][];
}) => Promise<BlossomAuthEvent>;

/** Log entry for blossom operations */
export interface BlossomLogEntry {
  timestamp: number;
  operation: 'get' | 'put' | 'has' | 'delete';
  server: string;
  hash: string;
  success: boolean;
  error?: string;
  bytes?: number;
}

/** Logger callback for blossom operations */
export type BlossomLogger = (entry: BlossomLogEntry) => void;

/** Callback for upload progress per-server */
export type BlossomUploadCallback = (serverUrl: string, status: 'uploaded' | 'skipped' | 'failed') => void;

export interface BlossomStoreConfig {
  /** Blossom servers to use */
  servers: (string | BlossomServer)[];
  /** Signer for write operations */
  signer?: BlossomSigner;
  /** Optional logger for operations */
  logger?: BlossomLogger;
  /** Optional callback for upload progress (per-server, per-chunk) */
  onUploadProgress?: BlossomUploadCallback;
  /** Timeout for a single Blossom read request (defaults to 60 seconds) */
  getTimeoutMs?: number;
  /** Timeout for a single Blossom upload request (defaults to 120 seconds) */
  putTimeoutMs?: number;
  /** Maximum concurrent uploads across overlapping push operations (defaults to 4). */
  maxConcurrentWrites?: number;
  /** Skip pre-upload HEAD probes; useful when the write endpoint handles duplicates. */
  skipExistenceCheck?: boolean;
}

/** Server health tracking for backoff */
interface ServerHealth {
  lastErrorTime: number;
  consecutiveErrors: number;
}

interface ReadServerStats {
  requests: number;
  successes: number;
  misses: number;
  failures: number;
  timeouts: number;
  srttMs: number;
  rttvarMs: number;
  lastSuccessMs?: number;
  lastFailureMs?: number;
}

interface ReadOutcome {
  serverUrl: string;
  data: Uint8Array | null;
  error?: Error;
}

interface InFlightReadRequest {
  server: BlossomServer;
  settled: boolean;
  abort: () => void;
  promise: Promise<ReadOutcome>;
}

interface SharedServerReadWaiter {
  settled: boolean;
  resolve: (result: ReadOutcome) => void;
  cleanup: () => void;
}

interface SharedServerRead {
  server: BlossomServer;
  controller: AbortController;
  cancelledByCaller: boolean;
  waiters: Set<SharedServerReadWaiter>;
}

/** Backoff config */
const BASE_BACKOFF_MS = 1000; // 1 second
const MAX_BACKOFF_MS = 60000; // 1 minute
const MAX_HASH_ATTEMPTS = 4; // Give up after this many attempts per hash
const HASH_ATTEMPTS_TTL_MS = 5 * 60_000; // 5 minutes
const MAX_HASH_ATTEMPTS_ENTRIES = 4_096;

/** Size threshold for existence check before upload (256KB) */
const EXISTENCE_CHECK_THRESHOLD = 256 * 1024;

/** Timeout for HEAD requests (15 seconds) */
const HEAD_TIMEOUT_MS = 15_000;
const DEFAULT_GET_TIMEOUT_MS = 60_000;
const PUT_TIMEOUT_MS = 120_000;
const MAX_DELETE_TIMEOUT_MS = 30_000;
const DEFAULT_MAX_CONCURRENT_WRITES = 4;
const MAX_WRITE_BACKOFF_WAIT_MS = 5_000;
const GET_HEDGE_INTERVAL_MS = 75;
const READ_SCORE_TIE_DELTA = 0.12;
const BLOB_BATCH_DOWNLOAD_MAGIC = new Uint8Array([72, 84, 66, 68, 86, 49, 0, 0]); // HTBDV1\0\0
const BLOB_BATCH_DOWNLOAD_CONTENT_TYPE = 'application/vnd.hashtree.blob-batch.v1+octet-stream';
const MAX_BLOSSOM_BLOB_BYTES = 64 * 1024 * 1024;
const MAX_BLOSSOM_BATCH_BYTES = 128 * 1024 * 1024;
const MAX_COALESCED_BATCH_HASHES = 64;
const DEFAULT_ROUTE_MAX_ATTEMPTS = 3;
const MAX_READ_RETRY_AFTER_MS = 2_000;
const ROUTE_RETRY_DELAYS_MS = [150, 400] as const;

function isRetryableReadStatus(status: number): boolean {
  return status === 408 || status === 429 || (status >= 500 && status <= 599);
}

function parseRetryAfterHeaderMs(value: string | null): number | null {
  if (!value) return null;
  const trimmed = value.trim();
  if (!trimmed) return null;
  const seconds = Number(trimmed);
  if (Number.isFinite(seconds) && seconds >= 0) {
    return Math.min(MAX_READ_RETRY_AFTER_MS, Math.round(seconds * 1_000));
  }
  const timestamp = Date.parse(trimmed);
  if (Number.isFinite(timestamp)) {
    return Math.min(MAX_READ_RETRY_AFTER_MS, Math.max(0, timestamp - Date.now()));
  }
  return null;
}

function computeReadRetryDelayMs(attempt: number, retryAfterHeader?: string | null): number {
  const fromHeader = parseRetryAfterHeaderMs(retryAfterHeader ?? null);
  if (fromHeader !== null) return fromHeader;
  const index = Math.min(Math.max(0, attempt - 1), ROUTE_RETRY_DELAYS_MS.length - 1);
  return ROUTE_RETRY_DELAYS_MS[index]!;
}

function sleepAbortable(ms: number, signal: AbortSignal): Promise<void> {
  if (signal.aborted) {
    return Promise.reject(
      signal.reason instanceof Error ? signal.reason : new DOMException('Aborted', 'AbortError'),
    );
  }
  if (ms <= 0) return Promise.resolve();
  return new Promise((resolve, reject) => {
    const onAbort = () => {
      clearTimeout(timer);
      reject(
        signal.reason instanceof Error ? signal.reason : new DOMException('Aborted', 'AbortError'),
      );
    };
    const timer = setTimeout(() => {
      signal.removeEventListener('abort', onAbort);
      resolve();
    }, ms);
    signal.addEventListener('abort', onAbort, { once: true });
  });
}

interface PendingBatchGroup {
  server: BlossomServer;
  hashes: string[];
  activeWaiters: number;
  abortController?: AbortController;
  waiters: Map<string, Array<{
    resolve: (data: Uint8Array | null) => void;
    reject: (error: Error) => void;
  }>>;
}

function toValidatedHashHex(hash: Hash): string {
  if (!(hash instanceof Uint8Array) || hash.length !== 32) {
    throw new Error('Blossom hash must be 32 bytes');
  }
  return toHex(hash);
}

function cancelResponseBody(response: Response): void {
  void response.body?.cancel?.().catch(() => {});
}

async function readResponseBytesBounded(
  response: Response,
  maxBytes: number,
  onChunk?: (bytes: number) => void,
  onActivity?: () => void,
  signal?: AbortSignal,
): Promise<Uint8Array> {
  const headerLength = response.headers?.get?.('content-length');
  let expectedLength = -1;
  if (headerLength !== null && headerLength !== undefined && headerLength !== '') {
    const parsedLength = Number(headerLength);
    if (Number.isFinite(parsedLength) && parsedLength > maxBytes) {
      await response.body?.cancel?.().catch(() => {});
      throw new Error(`Blossom response exceeds maximum size of ${maxBytes} bytes`);
    }
    if (Number.isSafeInteger(parsedLength) && parsedLength >= 0) {
      expectedLength = parsedLength;
    }
  }

  if (response.body && typeof response.body.getReader === 'function') {
    const reader = response.body.getReader();
    let firstChunk: Uint8Array | null = null;
    let buffer: Uint8Array | null = null;
    let bufferOffset = 0;
    let chunks: Uint8Array[] | null = null;
    let total = 0;
    let abortReject: ((err: unknown) => void) | undefined;
    const onAbort = () => {
      const reason = signal?.reason instanceof Error
        ? signal.reason
        : new DOMException('Blossom read aborted', 'AbortError');
      abortReject?.(reason);
      void reader.cancel(reason).catch(() => {});
    };
    const abortPromise = signal
      ? new Promise<never>((_, reject) => {
        abortReject = reject;
        if (signal.aborted) onAbort();
        else signal.addEventListener('abort', onAbort, { once: true });
      })
      : undefined;
    abortPromise?.catch(() => {});
    try {
      while (true) {
        onActivity?.();
        const readResult = abortPromise
          ? await Promise.race([reader.read(), abortPromise])
          : await reader.read();
        const { done, value } = readResult;
        if (signal?.aborted) {
          throw signal.reason instanceof Error
            ? signal.reason
            : new DOMException('Blossom read aborted', 'AbortError');
        }
        if (done) break;
        if (!value || value.byteLength === 0) continue;
        onActivity?.();
        total += value.byteLength;
        if (total > maxBytes) {
          await reader.cancel().catch(() => {});
          throw new Error(`Blossom response exceeds maximum size of ${maxBytes} bytes`);
        }
        onChunk?.(value.byteLength);
        if (firstChunk === null && buffer === null && chunks === null) {
          firstChunk = value;
        } else if (buffer !== null) {
          if (bufferOffset + value.byteLength <= buffer.byteLength) {
            buffer.set(value, bufferOffset);
            bufferOffset += value.byteLength;
          } else {
            chunks = [buffer.subarray(0, bufferOffset), value];
            buffer = null;
          }
        } else if (chunks !== null) {
          chunks.push(value);
        } else if (firstChunk !== null) {
          if (expectedLength >= total) {
            buffer = new Uint8Array(expectedLength);
            buffer.set(firstChunk, 0);
            buffer.set(value, firstChunk.byteLength);
            bufferOffset = total;
          } else {
            chunks = [firstChunk, value];
          }
          firstChunk = null;
        }
      }
    } finally {
      if (signal) signal.removeEventListener('abort', onAbort);
      reader.releaseLock();
    }
    if (buffer !== null) {
      return bufferOffset === buffer.byteLength ? buffer : buffer.slice(0, bufferOffset);
    }
    if (firstChunk !== null) {
      return firstChunk;
    }
    if (chunks === null) {
      return new Uint8Array(0);
    }
    const merged = new Uint8Array(total);
    let offset = 0;
    for (const chunk of chunks) {
      merged.set(chunk, offset);
      offset += chunk.byteLength;
    }
    return merged;
  }

  onActivity?.();
  const bytes = new Uint8Array(await response.arrayBuffer());
  onActivity?.();
  if (bytes.length > maxBytes) {
    throw new Error(`Blossom response exceeds maximum size of ${maxBytes} bytes`);
  }
  if (bytes.byteLength > 0) {
    onChunk?.(bytes.byteLength);
  }
  return bytes;
}

/** Per-hash failure tracking */
interface HashAttempts {
  attempts: number;
  lastAttempt: number;
}

function sleep(ms: number): Promise<void> {
  return new Promise((resolve) => {
    setTimeout(resolve, ms);
  });
}

function normalizeMaxConcurrentWrites(value: number | undefined): number {
  const normalized = value ?? DEFAULT_MAX_CONCURRENT_WRITES;
  if (!Number.isSafeInteger(normalized) || normalized < 1 || normalized > 32) {
    throw new Error('maxConcurrentWrites must be an integer between 1 and 32');
  }
  return normalized;
}

function defaultReadStats(): ReadServerStats {
  return {
    requests: 0,
    successes: 0,
    misses: 0,
    failures: 0,
    timeouts: 0,
    srttMs: 0,
    rttvarMs: 0,
  };
}

function computeDefaultReadPreference(server: BlossomServer): number {
  let score = server.write ? 0 : 0.08;
  try {
    const hostname = new URL(server.url).hostname.toLowerCase();
    if (hostname.includes('cdn') || hostname.includes('cache') || hostname.includes('edge')) {
      score += 0.06;
    }
    if (hostname.includes('upload') || hostname.includes('origin')) {
      score -= 0.04;
    }
  } catch {
    // Ignore invalid URLs and use the basic read/write preference only.
  }
  return score;
}

const BATCH_UNSUPPORTED_STATUSES = new Set([400, 401, 403, 404, 405, 501]);

function isBatchUnsupportedStatus(status: number): boolean {
  return BATCH_UNSUPPORTED_STATUSES.has(status);
}

function isFetchTransportError(error: unknown): boolean {
  return error instanceof TypeError;
}

export class BlossomStore implements StoreWithMeta {
  private readonly servers: BlossomServer[];
  private readonly readServers: BlossomServer[];
  private readonly writeServers: BlossomServer[];
  private readonly serverReadPreference = new Map<string, number>();
  private signer?: BlossomSigner;
  private logger?: BlossomLogger;
  private onUploadProgress?: BlossomUploadCallback;
  private getTimeoutMs: number;
  private putTimeoutMs: number;
  private maxConcurrentWrites: number;
  private skipExistenceCheck: boolean;
  private serverHealth: Map<string, ServerHealth> = new Map();
  private readStats: Map<string, ReadServerStats> = new Map();
  private pendingBatchReads: Map<string, PendingBatchGroup> = new Map();
  private inFlightServerReads: Map<string, SharedServerRead> = new Map();
  private batchUnsupportedServers: Set<string> = new Set();
  private hashAttempts: Map<string, HashAttempts> = new Map();
  private activeWrites = 0;
  private readonly writeWaiters: Array<(() => void) | undefined> = [];
  private writeWaitersHead = 0;

  constructor(config: BlossomStoreConfig) {
    this.servers = config.servers.map(s =>
      typeof s === 'string' ? { url: s, write: false } : s
    );
    this.readServers = this.servers.filter((server) => server.read !== false);
    this.writeServers = this.servers.filter((server) => server.write);
    for (const server of this.servers) {
      this.serverReadPreference.set(server.url, computeDefaultReadPreference(server));
    }
    this.signer = config.signer;
    this.logger = config.logger;
    this.onUploadProgress = config.onUploadProgress;
    this.getTimeoutMs = config.getTimeoutMs ?? DEFAULT_GET_TIMEOUT_MS;
    this.putTimeoutMs = config.putTimeoutMs ?? PUT_TIMEOUT_MS;
    this.maxConcurrentWrites = normalizeMaxConcurrentWrites(config.maxConcurrentWrites);
    this.skipExistenceCheck = config.skipExistenceCheck === true;
  }

  /** Get list of write-enabled server URLs */
  getWriteServers(): string[] {
    return this.writeServers.map(s => s.url);
  }

  /** Get read-enabled servers in configured order. */
  getReadServers(): BlossomServer[] {
    return this.readServers.slice();
  }

  /** Check whether a configured server URL is currently in error backoff. */
  isReadServerInBackoff(serverUrl: string): boolean {
    return this.isServerInBackoff(serverUrl);
  }

  /** True when at least one configured read server is not currently in error backoff. */
  hasAvailableReadServer(): boolean {
    return this.readServers.some((server) => !this.isServerInBackoff(server.url));
  }

  /** Check if server is in backoff period */
  private isServerInBackoff(serverUrl: string, now?: number): boolean {
    return this.serverBackoffRemainingMs(serverUrl, now) > 0;
  }

  private serverBackoffRemainingMs(serverUrl: string, now = Date.now()): number {
    const health = this.serverHealth.get(serverUrl);
    if (!health || health.consecutiveErrors === 0) return 0;

    const backoffMs = Math.min(
      BASE_BACKOFF_MS * Math.pow(2, health.consecutiveErrors - 1),
      MAX_BACKOFF_MS
    );
    return Math.max(0, backoffMs - (now - health.lastErrorTime));
  }

  /** Record server error */
  private recordError(serverUrl: string): void {
    const health = this.serverHealth.get(serverUrl) || { lastErrorTime: 0, consecutiveErrors: 0 };
    health.lastErrorTime = Date.now();
    health.consecutiveErrors++;
    this.serverHealth.set(serverUrl, health);
  }

  /** Record server success - reset backoff */
  private recordSuccess(serverUrl: string): void {
    this.serverHealth.delete(serverUrl);
  }

  private readStatsFor(serverUrl: string): ReadServerStats {
    const existing = this.readStats.get(serverUrl);
    if (existing) {
      return existing;
    }
    const created = defaultReadStats();
    this.readStats.set(serverUrl, created);
    return created;
  }

  private recordReadRequest(serverUrl: string): void {
    this.readStatsFor(serverUrl).requests += 1;
  }

  private recordReadMiss(serverUrl: string): void {
    this.readStatsFor(serverUrl).misses += 1;
  }

  private recordReadSuccess(serverUrl: string, elapsedMs: number): void {
    const stats = this.readStatsFor(serverUrl);
    const now = Date.now();
    stats.successes += 1;
    stats.lastSuccessMs = now;
    if (stats.srttMs === 0) {
      stats.srttMs = elapsedMs;
      stats.rttvarMs = elapsedMs / 2;
    } else {
      stats.rttvarMs = 0.75 * stats.rttvarMs + 0.25 * Math.abs(stats.srttMs - elapsedMs);
      stats.srttMs = 0.875 * stats.srttMs + 0.125 * elapsedMs;
    }
    this.recordSuccess(serverUrl);
  }

  private recordReadFailure(serverUrl: string): void {
    const stats = this.readStatsFor(serverUrl);
    stats.failures += 1;
    stats.lastFailureMs = Date.now();
    this.recordError(serverUrl);
  }

  private recordReadTimeout(serverUrl: string): void {
    const stats = this.readStatsFor(serverUrl);
    stats.timeouts += 1;
    stats.lastFailureMs = Date.now();
    this.recordError(serverUrl);
  }

  private readReliabilityScore(stats: ReadServerStats): number {
    return (stats.successes + 1) / (stats.requests + 2);
  }

  private readLatencyScore(stats: ReadServerStats): number {
    if (stats.srttMs <= 0) {
      return 0.5;
    }
    return Math.min(1, 500 / (stats.srttMs + 50));
  }

  private hasReadHistory(stats: ReadServerStats): boolean {
    return stats.requests > 0
      || stats.successes > 0
      || stats.misses > 0
      || stats.failures > 0
      || stats.timeouts > 0;
  }

  private defaultReadPreference(server: BlossomServer): number {
    return this.serverReadPreference.get(server.url) ?? computeDefaultReadPreference(server);
  }

  private scoreReadServer(server: BlossomServer, now: number): number {
    if (this.isServerInBackoff(server.url, now)) {
      return Number.NEGATIVE_INFINITY;
    }
    const stats = this.readStatsFor(server.url);
    const missPenalty = stats.requests > 0 ? (stats.misses / stats.requests) * 0.2 : 0;
    const failurePenalty = stats.requests > 0 ? ((stats.failures + stats.timeouts) / stats.requests) * 0.35 : 0;
    const recencyBonus = stats.lastSuccessMs && now - stats.lastSuccessMs < 60_000 ? 0.1 : 0;
    return this.defaultReadPreference(server)
      + 0.55 * this.readReliabilityScore(stats)
      + 0.3 * this.readLatencyScore(stats)
      + recencyBonus
      - missPenalty
      - failurePenalty;
  }

  private orderedReadServers(readServers: BlossomServer[], now = Date.now()): BlossomServer[] {
    if (readServers.length <= 1) {
      return readServers;
    }
    const scored = readServers.map((server) => ({
      server,
      score: this.scoreReadServer(server, now),
      pref: this.defaultReadPreference(server),
    }));
    scored.sort((left, right) => {
      const scoreDiff = right.score - left.score;
      if (Math.abs(scoreDiff) > Number.EPSILON) {
        return scoreDiff;
      }
      if (left.pref !== right.pref) {
        return right.pref - left.pref;
      }
      return left.server.url.localeCompare(right.server.url);
    });
    return scored.map((entry) => entry.server);
  }

  private shouldProbeMultipleReadServers(readServers: BlossomServer[], now = Date.now()): boolean {
    if (readServers.length <= 1) {
      return false;
    }
    const [best, next] = readServers;
    if (!best || !next) {
      return false;
    }
    const bestStats = this.readStatsFor(best.url);
    const nextStats = this.readStatsFor(next.url);
    if (!this.hasReadHistory(bestStats) || !this.hasReadHistory(nextStats)) {
      return false;
    }
    return (this.scoreReadServer(best, now) - this.scoreReadServer(next, now)) < READ_SCORE_TIE_DELTA;
  }

  private isTimeoutError(error: unknown): boolean {
    if (error instanceof Error) {
      return error.name === 'AbortError'
        || error.name === 'TimeoutError'
        || /timed?\s*out/i.test(error.message);
    }
    return false;
  }

  private async fetchBatchGroup(group: PendingBatchGroup): Promise<void> {
    const { server, hashes, waiters } = group;
    if (group.activeWaiters <= 0) {
      return;
    }
    const controller = new AbortController();
    group.abortController = controller;
    const timeoutId = setTimeout(() => {
      controller.abort(new DOMException(`Blossom batch read timed out after ${this.getTimeoutMs}ms`, 'TimeoutError'));
    }, this.getTimeoutMs);
    const signal = controller.signal;
    try {
      const response = await fetch(`${server.url}/blob/batch`, {
        method: 'POST',
        credentials: 'omit',
        headers: {
          'Accept': BLOB_BATCH_DOWNLOAD_CONTENT_TYPE,
          'Content-Type': 'application/json',
        },
        body: JSON.stringify({ hashes }),
        signal,
      });
      if (!response.ok) {
        cancelResponseBody(response);
        if (isBatchUnsupportedStatus(response.status)) {
          this.batchUnsupportedServers.add(server.url);
          for (const list of waiters.values()) {
            for (const w of list) w.resolve(null);
          }
          return;
        }
        throw new Error(`Blossom batch endpoint ${server.url} returned HTTP ${response.status}`);
      }

      const bytes = await readResponseBytesBounded(response, MAX_BLOSSOM_BATCH_BYTES);
      if (bytes.length < 12) {
        throw new Error(`Blossom batch endpoint ${server.url} returned a short response`);
      }
      for (let i = 0; i < BLOB_BATCH_DOWNLOAD_MAGIC.length; i += 1) {
        if (bytes[i] !== BLOB_BATCH_DOWNLOAD_MAGIC[i]) {
          throw new Error(`Blossom batch endpoint ${server.url} returned invalid framing`);
        }
      }

      const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
      const count = view.getUint32(8, false);
      const decodedEntries: Array<{ hashBytes: Uint8Array; hashHex: string; data: Uint8Array }> = [];
      let offset = 12;
      for (let i = 0; i < count; i += 1) {
        if (bytes.length - offset < 40) {
          throw new Error(`Blossom batch endpoint ${server.url} returned a truncated entry`);
        }
        const entryHash = bytes.subarray(offset, offset + 32);
        offset += 32;
        const len = Number(view.getBigUint64(offset, false));
        offset += 8;
        if (!Number.isSafeInteger(len) || bytes.length - offset < len) {
          throw new Error(`Blossom batch endpoint ${server.url} returned an invalid entry length`);
        }
        const entryHex = toHex(entryHash);
        if (waiters.has(entryHex)) {
          decodedEntries.push({
            hashBytes: entryHash,
            hashHex: entryHex,
            data: bytes.slice(offset, offset + len),
          });
        }
        offset += len;
      }

      const verified = await Promise.all(decodedEntries.map(async ({ hashBytes, hashHex, data }) => {
        const computed = await sha256(data);
        return { hashBytes, hashHex, data, valid: hashEquals(computed, hashBytes) };
      }));

      const resolved = new Set<string>();
      for (const { hashBytes, hashHex, data, valid } of verified) {
        const list = waiters.get(hashHex);
        if (!list || resolved.has(hashHex)) continue;
        resolved.add(hashHex);
        if (valid) {
          for (let i = 0; i < list.length; i += 1) {
            const payload = i === list.length - 1 ? data : new Uint8Array(data);
            list[i]!.resolve(markVerifiedBlobData(hashBytes, payload));
          }
        } else {
          const err = new Error(`Blossom batch endpoint ${server.url} returned data with a hash mismatch`);
          for (const w of list) w.reject(err);
        }
      }

      for (const [hashHex, list] of waiters) {
        if (!resolved.has(hashHex)) {
          for (const w of list) w.resolve(null);
        }
      }
    } catch (error) {
      const err = error instanceof Error ? error : new Error(String(error));
      for (const list of waiters.values()) {
        for (const w of list) w.reject(err);
      }
    } finally {
      clearTimeout(timeoutId);
      group.abortController = undefined;
    }
  }

  private getFromBatchEndpoint(
    server: BlossomServer,
    hashHex: string,
    signal: AbortSignal
  ): Promise<Uint8Array | null> {
    if (this.batchUnsupportedServers.has(server.url)) {
      return Promise.resolve(null);
    }
    if (signal.aborted) {
      return Promise.reject(
        signal.reason instanceof Error ? signal.reason : new Error('Blossom batch read aborted'),
      );
    }

    return new Promise<Uint8Array | null>((resolve, reject) => {
      let settled = false;
      let group = this.pendingBatchReads.get(server.url);
      if (!group) {
        group = { server, hashes: [], activeWaiters: 0, waiters: new Map() };
        this.pendingBatchReads.set(server.url, group);
        const scheduledGroup = group;
        queueMicrotask(() => {
          if (this.pendingBatchReads.get(server.url) === scheduledGroup) {
            this.pendingBatchReads.delete(server.url);
            void this.fetchBatchGroup(scheduledGroup);
          }
        });
      }
      const targetGroup = group;
      targetGroup.activeWaiters += 1;

      const onAbort = () => {
        if (settled) return;
        settled = true;
        targetGroup.activeWaiters = Math.max(0, targetGroup.activeWaiters - 1);
        if (targetGroup.activeWaiters === 0) {
          if (this.pendingBatchReads.get(server.url) === targetGroup) {
            this.pendingBatchReads.delete(server.url);
          }
          targetGroup.abortController?.abort(
            signal.reason instanceof Error ? signal.reason : new Error('Blossom batch read aborted'),
          );
        }
        reject(signal.reason instanceof Error ? signal.reason : new Error('Blossom batch read aborted'));
      };
      signal.addEventListener('abort', onAbort, { once: true });
      const waiter = {
        resolve: (data: Uint8Array | null) => {
          if (settled) return;
          settled = true;
          targetGroup.activeWaiters = Math.max(0, targetGroup.activeWaiters - 1);
          signal.removeEventListener('abort', onAbort);
          resolve(data);
        },
        reject: (error: Error) => {
          if (settled) return;
          settled = true;
          targetGroup.activeWaiters = Math.max(0, targetGroup.activeWaiters - 1);
          signal.removeEventListener('abort', onAbort);
          reject(error);
        },
      };

      let list = targetGroup.waiters.get(hashHex);
      if (!list) {
        list = [];
        targetGroup.waiters.set(hashHex, list);
        targetGroup.hashes.push(hashHex);
      }
      list.push(waiter);

      if (targetGroup.hashes.length >= MAX_COALESCED_BATCH_HASHES) {
        this.pendingBatchReads.delete(server.url);
        void this.fetchBatchGroup(targetGroup);
      }
    });
  }

  private async getRawBlobResponse(
    server: BlossomServer,
    hashHex: string,
    signal: AbortSignal,
  ): Promise<Response> {
    const url = `${server.url}/${hashHex}.bin`;
    const response = await fetch(url, { signal, credentials: 'omit' });
    if (response.status !== 404) {
      return response;
    }

    // Cancel the initial 404 body before issuing the cache-bypass retry.
    cancelResponseBody(response);

    // Immutable hash URLs can retain a stale browser/CDN negative cache entry.
    // Retry once while bypassing it before treating the response as a real miss.
    return await fetch(url, {
      signal,
      cache: 'reload',
      credentials: 'omit',
    });
  }

  private settleSharedServerRead(
    shared: SharedServerRead,
    cacheKey: string,
    hash: Hash,
    outcome: ReadOutcome,
  ): void {
    if (this.inFlightServerReads.get(cacheKey) === shared) {
      this.inFlightServerReads.delete(cacheKey);
    }
    const active = Array.from(shared.waiters);
    shared.waiters.clear();
    if (outcome.data) {
      const data = outcome.data;
      const lastIndex = active.length - 1;
      for (let i = 0; i < active.length; i += 1) {
        const waiter = active[i]!;
        if (waiter.settled) continue;
        waiter.settled = true;
        waiter.cleanup();
        const payload = i === lastIndex ? data : new Uint8Array(data);
        waiter.resolve({
          serverUrl: outcome.serverUrl,
          data: markVerifiedBlobData(hash, payload),
        });
      }
      return;
    }
    for (const waiter of active) {
      if (waiter.settled) continue;
      waiter.settled = true;
      waiter.cleanup();
      waiter.resolve(outcome);
    }
  }

  private startSharedServerRead(
    shared: SharedServerRead,
    cacheKey: string,
    hash: Hash,
    hashHex: string,
  ): void {
    const { server, controller } = shared;
    const startedAt = Date.now();
    this.recordReadRequest(server.url);
    let timedOut = false;
    const timeoutId = setTimeout(() => {
      timedOut = true;
      if (!controller.signal.aborted) {
        controller.abort(new DOMException(`Blossom read timed out after ${this.getTimeoutMs}ms`, 'TimeoutError'));
      }
    }, this.getTimeoutMs);
    const signal = controller.signal;
    let attemptedBatch = false;
    let batchError: Error | undefined;
    const tryBatchRead = async (): Promise<Uint8Array | null> => {
      if (signal.aborted) return null;
      attemptedBatch = true;
      try {
        return await this.getFromBatchEndpoint(server, hashHex, signal);
      } catch (error) {
        batchError = error instanceof Error ? error : new Error(String(error));
        return null;
      }
    };

    const run = async (): Promise<ReadOutcome> => {
      if (server.preferBatchReads) {
        const preferredBatchData = await tryBatchRead();
        if (preferredBatchData) {
          this.log({ operation: 'get', server: server.url, hash: hashHex, success: true, bytes: preferredBatchData.length });
          this.recordReadSuccess(server.url, Math.max(1, Date.now() - startedAt));
          return { serverUrl: server.url, data: preferredBatchData };
        }
      }

      const response = await this.getRawBlobResponse(server, hashHex, signal);
      const elapsedMs = Math.max(1, Date.now() - startedAt);
      if (response.ok) {
        if (isFetchTransportError(batchError)) {
          this.batchUnsupportedServers.add(server.url);
        }
        const data = await readResponseBytesBounded(response, MAX_BLOSSOM_BLOB_BYTES);
        const computed = await sha256(data);
        if (hashEquals(computed, hash)) {
          this.log({ operation: 'get', server: server.url, hash: hashHex, success: true, bytes: data.length });
          this.recordReadSuccess(server.url, elapsedMs);
          return { serverUrl: server.url, data };
        }
        this.log({ operation: 'get', server: server.url, hash: hashHex, success: false, error: 'Hash mismatch' });
        this.recordReadFailure(server.url);
        return {
          serverUrl: server.url,
          data: null,
          error: new Error(`Blossom server ${server.url} returned data with a hash mismatch`),
        };
      }

      cancelResponseBody(response);

      // Never amplify 5xx outages by firing a second POST /blob/batch to the
      // same failing server; only fall back to batch on 404/403 misses.
      const shouldTryBatch = !attemptedBatch
        && !signal.aborted
        && (response.status === 404 || response.status === 403);
      const batchData = shouldTryBatch ? await tryBatchRead() : null;
      if (batchData) {
        this.log({ operation: 'get', server: server.url, hash: hashHex, success: true, bytes: batchData.length });
        this.recordReadSuccess(server.url, Math.max(1, Date.now() - startedAt));
        return { serverUrl: server.url, data: batchData };
      }

      if (response.status === 404) {
        // If standard GET succeeded with 404, a transport/CORS error on the
        // custom POST /blob/batch endpoint means the server does not allow
        // POST /blob/batch (e.g. standard Blossom CORS allows GET/HEAD/PUT),
        // not that blob availability is uncertain.
        if (isFetchTransportError(batchError)) {
          this.batchUnsupportedServers.add(server.url);
          batchError = undefined;
        }
        this.log({ operation: 'get', server: server.url, hash: hashHex, success: false, error: '404' });
        this.recordReadMiss(server.url);
        return { serverUrl: server.url, data: null, error: batchError };
      }

      this.log({ operation: 'get', server: server.url, hash: hashHex, success: false, error: `${response.status}` });
      this.recordReadFailure(server.url);
      return {
        serverUrl: server.url,
        data: null,
        error: new Error(`Blossom server ${server.url} returned HTTP ${response.status}`),
      };
    };

    void run()
      .catch(async (error): Promise<ReadOutcome> => {
        const abortedByCaller = shared.cancelledByCaller && !timedOut;
        const shouldTryBatch = !attemptedBatch
          && !signal.aborted
          && !abortedByCaller
          && !this.isTimeoutError(error);
        const batchData = shouldTryBatch ? await tryBatchRead() : null;
        if (batchData) {
          this.log({ operation: 'get', server: server.url, hash: hashHex, success: true, bytes: batchData.length });
          this.recordReadSuccess(server.url, Math.max(1, Date.now() - startedAt));
          return { serverUrl: server.url, data: batchData };
        }
        if (!abortedByCaller) {
          this.log({
            operation: 'get',
            server: server.url,
            hash: hashHex,
            success: false,
            error: error instanceof Error ? error.message : 'Network error',
          });
          if (timedOut || this.isTimeoutError(error)) {
            this.recordReadTimeout(server.url);
          } else {
            this.recordReadFailure(server.url);
          }
        }
        return {
          serverUrl: server.url,
          data: null,
          error: error instanceof Error ? error : new Error(String(error)),
        };
      })
      .then((outcome) => {
        clearTimeout(timeoutId);
        this.settleSharedServerRead(shared, cacheKey, hash, outcome);
      });
  }

  private createInFlightReadRequest(
    server: BlossomServer,
    hash: Hash,
    hashHex: string,
    externalSignal?: AbortSignal,
  ): InFlightReadRequest {
    const cacheKey = `${server.url}\0${hashHex}`;
    let shared = this.inFlightServerReads.get(cacheKey);
    const shouldStart = !shared;
    if (!shared) {
      shared = {
        server,
        controller: new AbortController(),
        cancelledByCaller: false,
        waiters: new Set(),
      };
      this.inFlightServerReads.set(cacheKey, shared);
    }
    const targetShared = shared;

    let resolveWaiter!: (outcome: ReadOutcome) => void;
    const promise = new Promise<ReadOutcome>((resolve) => {
      resolveWaiter = resolve;
    });

    let onExternalAbort: (() => void) | undefined;
    const waiter: SharedServerReadWaiter = {
      settled: false,
      resolve: resolveWaiter,
      cleanup: () => {
        if (onExternalAbort) {
          externalSignal?.removeEventListener('abort', onExternalAbort);
        }
      },
    };
    targetShared.waiters.add(waiter);

    const cancelWaiter = (reason: unknown) => {
      if (waiter.settled) return;
      waiter.settled = true;
      waiter.cleanup();
      targetShared.waiters.delete(waiter);
      if (targetShared.waiters.size === 0) {
        if (this.inFlightServerReads.get(cacheKey) === targetShared) {
          this.inFlightServerReads.delete(cacheKey);
        }
        targetShared.cancelledByCaller = true;
        if (!targetShared.controller.signal.aborted) {
          targetShared.controller.abort(reason);
        }
      }
      resolveWaiter({
        serverUrl: server.url,
        data: null,
        error: reason instanceof Error ? reason : new DOMException('Blossom read aborted', 'AbortError'),
      });
    };

    if (externalSignal) {
      onExternalAbort = () => {
        cancelWaiter(externalSignal.reason ?? new DOMException('Blossom read aborted', 'AbortError'));
      };
      if (externalSignal.aborted) {
        onExternalAbort();
      } else {
        externalSignal.addEventListener('abort', onExternalAbort, { once: true });
      }
    }

    if (shouldStart && targetShared.waiters.size > 0) {
      this.startSharedServerRead(targetShared, cacheKey, hash, hashHex);
    }

    return {
      server,
      settled: false,
      abort: () => {
        cancelWaiter(new DOMException('Blossom read cancelled', 'AbortError'));
      },
      promise,
    };
  }

  private hasPendingReadRequests(requests: InFlightReadRequest[]): boolean {
    return requests.some((request) => !request.settled);
  }

  private async waitForNextReadResult(
    requests: InFlightReadRequest[],
    waitMs?: number,
    externalSignal?: AbortSignal,
  ): Promise<{
    request: InFlightReadRequest;
    serverUrl: string;
    data: Uint8Array | null;
    error?: Error;
  } | null> {
    const active = requests.filter((request) => !request.settled);
    if (active.length === 0) {
      return null;
    }
    const racers: Array<Promise<{
      request: InFlightReadRequest;
      serverUrl: string;
      data: Uint8Array | null;
      error?: Error;
    } | null>> = active.map((request) => request.promise.then((value) => ({ request, ...value })));
    let timerId: ReturnType<typeof setTimeout> | undefined;
    let onAbort: (() => void) | undefined;
    if (waitMs !== undefined) {
      racers.push(new Promise<null>((resolve) => {
        timerId = setTimeout(() => resolve(null), waitMs);
      }));
    }
    if (externalSignal) {
      racers.push(new Promise<null>((resolve) => {
        if (externalSignal.aborted) {
          resolve(null);
          return;
        }
        onAbort = () => resolve(null);
        externalSignal.addEventListener('abort', onAbort, { once: true });
      }));
    }
    let result: {
      request: InFlightReadRequest;
      serverUrl: string;
      data: Uint8Array | null;
      error?: Error;
    } | null;
    try {
      result = await Promise.race(racers);
    } finally {
      if (timerId !== undefined) clearTimeout(timerId);
      if (onAbort) externalSignal?.removeEventListener('abort', onAbort);
    }
    if (!result) {
      return null;
    }
    result.request.settled = true;
    return result;
  }

  /** Check if we should give up on a hash (too many failures within TTL) */
  private shouldGiveUpOnHash(hashHex: string): boolean {
    const attempts = this.hashAttempts.get(hashHex);
    if (!attempts) return false;
    if (Date.now() - attempts.lastAttempt >= HASH_ATTEMPTS_TTL_MS) {
      this.hashAttempts.delete(hashHex);
      return false;
    }
    return attempts.attempts >= MAX_HASH_ATTEMPTS;
  }

  /** Record a failed attempt for a hash with bounded LRU capacity and TTL reset */
  private recordHashFailure(hashHex: string): void {
    const now = Date.now();
    const existing = this.hashAttempts.get(hashHex);
    if (existing && now - existing.lastAttempt < HASH_ATTEMPTS_TTL_MS) {
      existing.attempts += 1;
      existing.lastAttempt = now;
      this.hashAttempts.delete(hashHex);
      this.hashAttempts.set(hashHex, existing);
      return;
    }
    if (existing) {
      this.hashAttempts.delete(hashHex);
    }
    while (this.hashAttempts.size >= MAX_HASH_ATTEMPTS_ENTRIES) {
      const oldest = this.hashAttempts.keys().next().value;
      if (oldest === undefined) break;
      this.hashAttempts.delete(oldest);
    }
    this.hashAttempts.set(hashHex, { attempts: 1, lastAttempt: now });
  }

  /** Clear hash failure tracking on success */
  private clearHashFailure(hashHex: string): void {
    this.hashAttempts.delete(hashHex);
  }

  private log(entry: Omit<BlossomLogEntry, 'timestamp'>) {
    this.logger?.({ ...entry, timestamp: Date.now() });
  }

  /**
   * Create auth header for Blossom
   */
  private async createAuthHeader(
    method: string,
    hashHex: string,
    _contentType?: string
  ): Promise<string> {
    if (!this.signer) {
      throw new Error('Signer required for authenticated requests');
    }

    const nowSec = Math.floor(Date.now() / 1000);
    const expiration = nowSec + 300; // 5 min

    const tags: string[][] = [
      ['t', method.toLowerCase()],
      ['x', hashHex],
      ['expiration', expiration.toString()],
    ];

    const event = await this.signer({
      kind: 24242,
      created_at: nowSec,
      content: `${method} ${hashHex}`,
      tags,
    });

    return `Nostr ${btoa(JSON.stringify(event))}`;
  }

  async put(hash: Hash, data: Uint8Array, contentType?: string): Promise<boolean> {
    const hashHex = toValidatedHashHex(hash);

    // Check if we've given up on this hash
    if (this.shouldGiveUpOnHash(hashHex)) {
      // Silently return false - we've tried enough times
      return false;
    }

    // Verify hash matches data before acquiring a write permit
    const computed = await sha256(data);
    if (!hashEquals(computed, hash)) {
      throw new Error('Hash does not match data');
    }

    if (this.writeServers.length === 0) {
      throw new Error('No write-enabled server configured');
    }

    await this.acquireWriteSlot();
    try {
      return await this.doPut(hashHex, data, contentType);
    } finally {
      this.releaseWriteSlot();
    }
  }

  private async acquireWriteSlot(): Promise<void> {
    if (this.activeWrites < this.maxConcurrentWrites) {
      this.activeWrites += 1;
      return;
    }
    await new Promise<void>((resolve) => this.writeWaiters.push(resolve));
  }

  private releaseWriteSlot(): void {
    while (this.writeWaitersHead < this.writeWaiters.length) {
      const next = this.writeWaiters[this.writeWaitersHead];
      this.writeWaiters[this.writeWaitersHead] = undefined;
      this.writeWaitersHead += 1;
      if (this.writeWaitersHead >= this.writeWaiters.length) {
        this.writeWaiters.length = 0;
        this.writeWaitersHead = 0;
      } else if (this.writeWaitersHead >= 64 && this.writeWaitersHead * 2 >= this.writeWaiters.length) {
        this.writeWaiters.splice(0, this.writeWaitersHead);
        this.writeWaitersHead = 0;
      }
      if (next) {
        next();
        return;
      }
    }
    this.activeWrites -= 1;
  }

  private async doPut(hashHex: string, data: Uint8Array, contentType?: string): Promise<boolean> {
    const allWriteServers = this.writeServers;

    // Filter to write-enabled servers not in backoff
    let now = Date.now();
    let writeServers = allWriteServers.filter(s => !this.isServerInBackoff(s.url, now));
    if (writeServers.length === 0) {
      let retryDelayMs = Infinity;
      for (const s of allWriteServers) {
        const remaining = this.serverBackoffRemainingMs(s.url, now);
        if (remaining > 0 && remaining < retryDelayMs) {
          retryDelayMs = remaining;
        }
      }
      if (Number.isFinite(retryDelayMs) && retryDelayMs > 0) {
        // Release the write permit during backoff sleep so other work is not stalled.
        this.releaseWriteSlot();
        try {
          await sleep(Math.min(retryDelayMs, MAX_WRITE_BACKOFF_WAIT_MS));
        } finally {
          await this.acquireWriteSlot();
        }
        now = Date.now();
        writeServers = allWriteServers.filter(s => !this.isServerInBackoff(s.url, now));
      }
    }
    if (writeServers.length === 0) {
      this.recordHashFailure(hashHex);
      throw new Error('All write servers are in backoff');
    }

    // Share one lazy auth header across all servers that actually need an upload
    // so NIP-07 extensions are only prompted once per chunk.
    let authHeaderPromise: Promise<string> | null = null;
    const getAuthHeader = (): Promise<string> => {
      if (!authHeaderPromise) {
        authHeaderPromise = this.createAuthHeader('upload', hashHex, contentType);
      }
      return authHeaderPromise;
    };

    const checkExistence = !this.skipExistenceCheck && data.length >= EXISTENCE_CHECK_THRESHOLD;

    // Upload to all available write servers independently in parallel and resolve as soon as
    // any write server confirms the blob so a slow or hung Blossom server never blocks writes.
    // Remaining in-flight servers finish in the background and update their health/backoff state.
    const serverPromises = writeServers.map(async (server): Promise<boolean> => {
      try {
        if (checkExistence) {
          const exists = await this.hasOnServer(server, hashHex);
          if (exists) {
            this.log({ operation: 'put', server: server.url, hash: hashHex, success: true, bytes: 0 });
            this.onUploadProgress?.(server.url, 'skipped');
            return false;
          }
        }

        const authHeader = await getAuthHeader();
        const response = await fetch(`${server.url}/upload`, {
          method: 'PUT',
          credentials: 'omit',
          signal: AbortSignal.timeout(this.putTimeoutMs),
          headers: {
            'Authorization': authHeader,
            'Content-Type': contentType || 'application/octet-stream',
            'X-SHA-256': hashHex,
          },
          body: new Blob([data as BlobPart]),
        });

        if (!response.ok && response.status !== 409) {
          const text = await response.text();
          const error = `${response.status} ${text}`;
          this.log({ operation: 'put', server: server.url, hash: hashHex, success: false, error });
          this.recordError(server.url);
          this.onUploadProgress?.(server.url, 'failed');
          throw new Error(`${server.url}: ${error}`);
        }

        // 200 (BUD-02) means already exists; 409 is accepted for older servers.
        const alreadyExisted = response.status === 200 || response.status === 409;

        // Verify blossom received the correct data by checking returned hash
        if (response.status === 409) {
          cancelResponseBody(response);
        } else {
          try {
            const result = await response.json();
            if (result.sha256 && result.sha256 !== hashHex) {
              const error = `Hash mismatch: sent ${hashHex}, server got ${result.sha256}`;
              this.log({ operation: 'put', server: server.url, hash: hashHex, success: false, error });
              this.recordError(server.url);
              this.onUploadProgress?.(server.url, 'failed');
              throw new Error(`${server.url}: ${error}`);
            }
          } catch (e) {
            // JSON parse error is fine - some servers may not return JSON
            if (e instanceof SyntaxError) {
              // Ignore JSON parse errors
            } else {
              throw e;
            }
          }
        }

        this.log({ operation: 'put', server: server.url, hash: hashHex, success: true, bytes: data.length });
        this.recordSuccess(server.url);
        this.onUploadProgress?.(server.url, alreadyExisted ? 'skipped' : 'uploaded');
        return !alreadyExisted; // true if new, false if already existed
      } catch (e) {
        const error = e instanceof Error ? e.message : String(e);
        if (!error.includes(server.url)) { // Don't double-log
          this.log({ operation: 'put', server: server.url, hash: hashHex, success: false, error });
          this.recordError(server.url);
          this.onUploadProgress?.(server.url, 'failed');
        }
        throw e;
      }
    });

    const uploaded = await new Promise<boolean>((resolve, reject) => {
      let settled = false;
      let remaining = serverPromises.length;
      let firstError: unknown;
      let hasFirstError = false;

      for (const promise of serverPromises) {
        promise.then(
          (wasUploaded) => {
            if (!settled) {
              settled = true;
              resolve(wasUploaded);
            }
          },
          (err) => {
            if (!hasFirstError) {
              hasFirstError = true;
              firstError = err;
            }
            remaining -= 1;
            if (!settled && remaining === 0) {
              settled = true;
              this.recordHashFailure(hashHex);
              reject(new Error(`Blossom upload failed: ${firstError}`));
            }
          },
        );
      }
    });

    // Success - clear any previous failure tracking for this hash
    this.clearHashFailure(hashHex);
    return uploaded;
  }

  async get(hash: Hash, signal?: AbortSignal): Promise<Uint8Array | null> {
    return await this.getFromReadServers(hash, this.readServers, signal);
  }

  async getFromServers(hash: Hash, serverUrls: readonly string[], signal?: AbortSignal): Promise<Uint8Array | null> {
    if (signal?.aborted) {
      throw signal.reason instanceof Error ? signal.reason : new DOMException('Blossom read aborted', 'AbortError');
    }
    const requested = new Set<string>();
    for (const serverUrl of serverUrls) {
      const trimmed = `${serverUrl}`.trim();
      if (trimmed) requested.add(trimmed);
    }
    if (requested.size === 0) {
      return null;
    }

    const matchingReadServers = this.readServers.filter((server) => requested.has(server.url));
    return await this.getFromReadServers(hash, matchingReadServers, signal);
  }

  private async getFromReadServers(
    hash: Hash,
    matchingReadServers: BlossomServer[],
    signal?: AbortSignal,
  ): Promise<Uint8Array | null> {
    if (signal?.aborted) {
      throw signal.reason instanceof Error ? signal.reason : new DOMException('Blossom read aborted', 'AbortError');
    }
    if (matchingReadServers.length === 0) {
      return null;
    }

    const hashHex = toValidatedHashHex(hash);
    const now = Date.now();
    const readServers = matchingReadServers.filter((server) => !this.isServerInBackoff(server.url, now));
    if (readServers.length === 0) {
      // Preserve uncertainty when servers are configured but temporarily in backoff
      // so routers do not treat server outages as authoritative 404 misses.
      throw new Error('All Blossom read servers are in backoff');
    }

    const orderedServers = this.orderedReadServers(readServers, now);
    const requests: InFlightReadRequest[] = [];
    const errors: Error[] = [];
    let nextServerIndex = 0;

    const abortPending = (): void => {
      for (const req of requests) {
        if (!req.settled) req.abort();
      }
    };

    const launchNext = (count: number): void => {
      for (let launched = 0; launched < count && nextServerIndex < orderedServers.length; launched += 1) {
        const server = orderedServers[nextServerIndex]!;
        nextServerIndex += 1;
        requests.push(this.createInFlightReadRequest(server, hash, hashHex, signal));
      }
    };

    launchNext(this.shouldProbeMultipleReadServers(orderedServers, now) ? Math.min(2, orderedServers.length) : 1);

    try {
      while (this.hasPendingReadRequests(requests) || nextServerIndex < orderedServers.length) {
        if (signal?.aborted) {
          abortPending();
          throw signal.reason instanceof Error ? signal.reason : new DOMException('Blossom read aborted', 'AbortError');
        }
        const result = await this.waitForNextReadResult(
          requests,
          nextServerIndex < orderedServers.length ? GET_HEDGE_INTERVAL_MS : undefined,
          signal,
        );
        if (signal?.aborted) {
          abortPending();
          throw signal.reason instanceof Error ? signal.reason : new DOMException('Blossom read aborted', 'AbortError');
        }
        if (result?.data) {
          abortPending();
          return result.data;
        }
        if (result?.error) {
          errors.push(result.error);
        }
        if (result === null && nextServerIndex < orderedServers.length) {
          launchNext(1);
          continue;
        }
        if (nextServerIndex < orderedServers.length && !this.hasPendingReadRequests(requests)) {
          launchNext(1);
        }
      }
    } catch (error) {
      abortPending();
      throw error;
    }

    if (errors.length > 0) {
      throw new AggregateError(errors, `Blossom availability is uncertain: ${errors[0]!.message}`);
    }
    return null;
  }

  async has(hash: Hash): Promise<boolean> {
    const hashHex = toValidatedHashHex(hash);
    const now = Date.now();
    const available = this.readServers.filter((server) => !this.isServerInBackoff(server.url, now));
    if (available.length === 0) {
      return false;
    }
    const ordered = this.orderedReadServers(available, now);
    if (ordered.length === 1) {
      return await this.hasOnServer(ordered[0]!, hashHex);
    }

    const controller = new AbortController();
    return await new Promise<boolean>((resolve) => {
      let settled = false;
      let remaining = ordered.length;
      for (const server of ordered) {
        void this.hasOnServer(server, hashHex, controller.signal).then((exists) => {
          if (settled) return;
          if (exists) {
            settled = true;
            controller.abort();
            resolve(true);
            return;
          }
          remaining -= 1;
          if (remaining === 0) {
            settled = true;
            resolve(false);
          }
        });
      }
    });
  }

  private async hasOnServer(
    server: BlossomServer,
    hashHex: string,
    externalSignal?: AbortSignal,
  ): Promise<boolean> {
    const controller = new AbortController();
    let abortedByExternal = false;
    const onExternalAbort = () => {
      abortedByExternal = true;
      if (!controller.signal.aborted) {
        controller.abort(externalSignal?.reason);
      }
    };
    if (externalSignal) {
      if (externalSignal.aborted) {
        return false;
      }
      externalSignal.addEventListener('abort', onExternalAbort, { once: true });
    }
    const timeoutId = setTimeout(() => {
      if (!controller.signal.aborted) {
        controller.abort(new DOMException(`Blossom HEAD timed out after ${HEAD_TIMEOUT_MS}ms`, 'TimeoutError'));
      }
    }, HEAD_TIMEOUT_MS);

    try {
      const response = await fetch(`${server.url}/${hashHex}.bin`, {
        method: 'HEAD',
        credentials: 'omit',
        signal: controller.signal,
      });
      cancelResponseBody(response);
      if (response.ok) {
        this.log({ operation: 'has', server: server.url, hash: hashHex, success: true });
        this.recordSuccess(server.url);
        return true;
      }
      // 404 is expected, not an error - don't backoff
      // Other errors trigger backoff
      if (response.status !== 404 && response.status >= 500) {
        this.recordError(server.url);
      }
    } catch (e) {
      if (!abortedByExternal) {
        this.log({ operation: 'has', server: server.url, hash: hashHex, success: false, error: e instanceof Error ? e.message : 'Network error' });
        this.recordError(server.url);
      }
    } finally {
      clearTimeout(timeoutId);
      externalSignal?.removeEventListener('abort', onExternalAbort);
    }

    return false;
  }

  async delete(hash: Hash): Promise<boolean> {
    const writeServer = this.writeServers[0];
    if (!writeServer) {
      throw new Error('No write-enabled server configured');
    }

    const hashHex = toValidatedHashHex(hash);
    const authHeader = await this.createAuthHeader('delete', hashHex);

    const response = await fetch(`${writeServer.url}/${hashHex}.bin`, {
      method: 'DELETE',
      credentials: 'omit',
      signal: AbortSignal.timeout(Math.min(this.putTimeoutMs, MAX_DELETE_TIMEOUT_MS)),
      headers: {
        'Authorization': authHeader,
      },
    });

    if (!response.ok) {
      if (response.status === 404) {
        cancelResponseBody(response);
        return false;
      }
      const text = await response.text();
      throw new Error(`Blossom delete failed: ${response.status} ${text}`);
    }

    cancelResponseBody(response);
    return true;
  }
}

export interface BlossomBlobRouteOptions {
  /** Optional stable route ID (defaults to `blossom:${normalizedUrl}`). */
  id?: string;
  /** Optional route group ID (defaults to `'blossom'`). */
  groupId?: string;
  /** Optional fallback tier (defaults to 0). */
  tier?: number;
  /** Path suffixes to try in order on HTTP 404 (defaults to `['.bin', '']`). */
  suffixes?: readonly string[];
  /** Optional per-request overall timeout cap in milliseconds. */
  timeoutMs?: number;
  /** Optional idle cutoff in ms while awaiting headers or the next body chunk. */
  stallTimeoutMs?: number;
  /** Max attempts per URL on retryable HTTP (408/429/5xx) or transient network/stall errors (defaults to 3). */
  maxAttempts?: number;
  /** Retry an HTTP 404 once with `cache: 'reload'` to bypass stale negative caches. */
  retry404Reload?: boolean;
  /** Fetch redirect policy (defaults to `'error'`). */
  redirect?: RequestRedirect;
  /** Fetch referrer policy (defaults to `'no-referrer'`). */
  referrerPolicy?: ReferrerPolicy;
  /** Optional custom fetch implementation (defaults to `globalThis.fetch`). */
  fetch?: typeof fetch;
  /** Optional logger callback for read outcomes. */
  logger?: BlossomLogger;
}

function normalizeBlossomServerUrl(serverUrl: string): string {
  const trimmed = serverUrl.trim().replace(/\/+$/, '');
  if (!trimmed) {
    throw new Error('Blossom server URL must not be empty');
  }
  const parsed = new URL(trimmed);
  if (parsed.protocol !== 'https:' && parsed.protocol !== 'http:') {
    throw new Error(`Unsupported Blossom server protocol: ${parsed.protocol}`);
  }
  return parsed.toString().replace(/\/+$/, '');
}

/**
 * Single-server Blossom read route for use directly inside `BlobRouter`.
 * Enforces streaming byte bounds, idle stall cutoffs, bounded transient retries,
 * hardened fetch defaults, 404 suffix fallback, and one-shot SHA-256 verification.
 */
export class BlossomBlobRoute implements BlobRoute {
  readonly id: string;
  readonly groupId: string;
  readonly tier: number;
  readonly serverUrl: string;
  private readonly suffixes: readonly string[];
  private readonly timeoutMs?: number;
  private readonly stallTimeoutMs?: number;
  private readonly maxAttempts: number;
  private readonly retry404Reload: boolean;
  private readonly redirect: RequestRedirect;
  private readonly referrerPolicy: ReferrerPolicy;
  private readonly fetchImpl?: typeof fetch;
  private readonly logger?: BlossomLogger;

  constructor(serverUrl: string, options: BlossomBlobRouteOptions = {}) {
    this.serverUrl = normalizeBlossomServerUrl(serverUrl);
    this.id = options.id ?? `blossom:${this.serverUrl}`;
    if (!this.id) throw new Error('Blob route identity must not be empty');
    this.groupId = options.groupId ?? 'blossom';
    this.tier = options.tier ?? 0;
    if (!Number.isSafeInteger(this.tier) || this.tier < 0) {
      throw new RangeError('Blob route tier must be a non-negative integer');
    }
    const suffixes = options.suffixes ?? ['.bin', ''];
    if (suffixes.length === 0) {
      throw new RangeError('BlossomBlobRoute suffixes must not be empty');
    }
    this.suffixes = [...suffixes];
    if (options.timeoutMs !== undefined && (!Number.isFinite(options.timeoutMs) || options.timeoutMs < 1)) {
      throw new RangeError('BlossomBlobRoute timeoutMs must be at least 1ms');
    }
    if (options.stallTimeoutMs !== undefined && (!Number.isFinite(options.stallTimeoutMs) || options.stallTimeoutMs < 1)) {
      throw new RangeError('BlossomBlobRoute stallTimeoutMs must be at least 1ms');
    }
    const maxAttempts = options.maxAttempts ?? DEFAULT_ROUTE_MAX_ATTEMPTS;
    if (!Number.isSafeInteger(maxAttempts) || maxAttempts < 1) {
      throw new RangeError('BlossomBlobRoute maxAttempts must be an integer of at least 1');
    }
    this.timeoutMs = options.timeoutMs;
    this.stallTimeoutMs = options.stallTimeoutMs;
    this.maxAttempts = maxAttempts;
    this.retry404Reload = options.retry404Reload === true;
    this.redirect = options.redirect ?? 'error';
    this.referrerPolicy = options.referrerPolicy ?? 'no-referrer';
    this.fetchImpl = options.fetch;
    this.logger = options.logger;
  }

  async read(request: BlobRequest, context?: BlobRouteContext): Promise<BlobReply> {
    const hashHex = toValidatedHashHex(request.hash);
    const outerSignal = context?.signal;
    if (outerSignal?.aborted) {
      throw outerSignal.reason instanceof Error
        ? outerSignal.reason
        : new DOMException('Blossom read aborted', 'AbortError');
    }

    let maxBytes = BLOB_MAX_BYTES;
    if (context?.maxBytes !== undefined) {
      if (!Number.isSafeInteger(context.maxBytes) || context.maxBytes < 0) {
        throw new RangeError('Blob maxBytes must be a non-negative integer');
      }
      maxBytes = Math.min(BLOB_MAX_BYTES, context.maxBytes);
    }

    let effectiveTimeoutMs: number | undefined = this.timeoutMs;
    if (context?.deadlineMs !== undefined) {
      const remainingMs = context.deadlineMs - Date.now();
      if (remainingMs <= 0) {
        throw new DOMException('Blossom read deadline expired', 'TimeoutError');
      }
      effectiveTimeoutMs = effectiveTimeoutMs !== undefined
        ? Math.min(effectiveTimeoutMs, remainingMs)
        : remainingMs;
    }

    const deadlineMs = effectiveTimeoutMs !== undefined && Number.isFinite(effectiveTimeoutMs)
      ? Date.now() + effectiveTimeoutMs
      : undefined;

    const controller = new AbortController();
    const onOuterAbort = () => {
      if (!controller.signal.aborted) {
        controller.abort(
          outerSignal?.reason instanceof Error
            ? outerSignal.reason
            : new DOMException('Blossom read aborted', 'AbortError'),
        );
      }
    };
    if (outerSignal) {
      outerSignal.addEventListener('abort', onOuterAbort, { once: true });
    }
    let timeoutId: ReturnType<typeof setTimeout> | undefined;
    if (effectiveTimeoutMs !== undefined && Number.isFinite(effectiveTimeoutMs)) {
      timeoutId = setTimeout(() => {
        if (!controller.signal.aborted) {
          controller.abort(
            new DOMException(`Blossom read timed out after ${effectiveTimeoutMs}ms`, 'TimeoutError'),
          );
        }
      }, effectiveTimeoutMs);
    }

    const fetchFn = this.fetchImpl ?? globalThis.fetch;
    let maxReportedBytes = 0;
    const makeAttemptOnChunk = context?.onChunk
      ? () => {
        let attemptBytes = 0;
        return (delta: number) => {
          if (delta <= 0) return;
          attemptBytes += delta;
          if (attemptBytes > maxReportedBytes) {
            const advance = attemptBytes - maxReportedBytes;
            maxReportedBytes = attemptBytes;
            context.onChunk!(advance);
          }
        };
      }
      : undefined;

    let sawNotFound = false;
    try {
      for (let i = 0; i < this.suffixes.length; i += 1) {
        const suffix = this.suffixes[i]!;
        const url = `${this.serverUrl}/${hashHex}${suffix}`;
        let suffixMiss = false;

        for (let attempt = 1; attempt <= this.maxAttempts; attempt += 1) {
          if (controller.signal.aborted) {
            throw controller.signal.reason instanceof Error
              ? controller.signal.reason
              : new DOMException('Blossom read aborted', 'AbortError');
          }

          const attemptController = new AbortController();
          const onReadAbort = () => {
            if (!attemptController.signal.aborted) {
              attemptController.abort(controller.signal.reason);
            }
          };
          controller.signal.addEventListener('abort', onReadAbort, { once: true });
          let stallTimer: ReturnType<typeof setTimeout> | undefined;
          let stalled = false;
          const resetStall = this.stallTimeoutMs !== undefined
            ? () => {
              if (stallTimer !== undefined) clearTimeout(stallTimer);
              stallTimer = setTimeout(() => {
                stalled = true;
                if (!attemptController.signal.aborted) {
                  attemptController.abort(
                    new DOMException(`Blossom read stalled after ${this.stallTimeoutMs}ms`, 'TimeoutError'),
                  );
                }
              }, this.stallTimeoutMs);
            }
            : undefined;
          const clearStall = () => {
            if (stallTimer !== undefined) {
              clearTimeout(stallTimer);
              stallTimer = undefined;
            }
          };

          const canRetry = () =>
            attempt < this.maxAttempts
            && !controller.signal.aborted
            && (deadlineMs === undefined || deadlineMs - Date.now() > 50);

          let retryDelayMs: number | null = null;
          try {
            resetStall?.();
            let response = await fetchFn(url, {
              signal: attemptController.signal,
              credentials: 'omit',
              redirect: this.redirect,
              referrerPolicy: this.referrerPolicy,
            });
            clearStall();
            if (response.status === 404 && this.retry404Reload) {
              cancelResponseBody(response);
              resetStall?.();
              response = await fetchFn(url, {
                signal: attemptController.signal,
                cache: 'reload',
                credentials: 'omit',
                redirect: this.redirect,
                referrerPolicy: this.referrerPolicy,
              });
              clearStall();
            }
            if (response.status === 404) {
              cancelResponseBody(response);
              sawNotFound = true;
              suffixMiss = true;
              break;
            }
            if (isRetryableReadStatus(response.status)) {
              const retryAfter = response.headers?.get?.('retry-after') ?? null;
              cancelResponseBody(response);
              if (canRetry()) {
                retryDelayMs = computeReadRetryDelayMs(attempt, retryAfter);
              } else {
                const error = `Blossom server ${this.serverUrl} returned HTTP ${response.status}`;
                this.logger?.({
                  timestamp: Date.now(),
                  operation: 'get',
                  server: this.serverUrl,
                  hash: hashHex,
                  success: false,
                  error: `${response.status}`,
                });
                throw new Error(error);
              }
            } else if (!response.ok) {
              cancelResponseBody(response);
              // A fallback suffix (e.g. extensionless path on a .bin-canonical CDN)
              // returning 3xx after an earlier 404 is still a clean miss, not a mirror outage.
              if (sawNotFound && i > 0 && response.status >= 300 && response.status < 400) {
                suffixMiss = true;
                break;
              }
              const error = `Blossom server ${this.serverUrl} returned HTTP ${response.status}`;
              this.logger?.({
                timestamp: Date.now(),
                operation: 'get',
                server: this.serverUrl,
                hash: hashHex,
                success: false,
                error: `${response.status}`,
              });
              throw new Error(error);
            } else {
              const data = await readResponseBytesBounded(
                response,
                maxBytes,
                makeAttemptOnChunk?.(),
                resetStall,
                attemptController.signal,
              );
              clearStall();
              const computed = await sha256(data);
              if (!hashEquals(computed, request.hash)) {
                this.logger?.({
                  timestamp: Date.now(),
                  operation: 'get',
                  server: this.serverUrl,
                  hash: hashHex,
                  success: false,
                  error: 'Hash mismatch',
                });
                throw new Error(`Blossom server ${this.serverUrl} returned data with a hash mismatch`);
              }

              this.logger?.({
                timestamp: Date.now(),
                operation: 'get',
                server: this.serverUrl,
                hash: hashHex,
                success: true,
                bytes: data.byteLength,
              });
              return blobData(markVerifiedBlobData(hashHex, data));
            }
          } catch (error) {
            clearStall();
            if (controller.signal.aborted) {
              throw error;
            }
            // When an earlier suffix already returned HTTP 404 and the fallback suffix
            // fails with a fetch/redirect TypeError (e.g. 308 rejected by redirect: 'error'),
            // preserve the clean 404 miss instead of cooling down a healthy server.
            if (sawNotFound && i > 0 && !stalled && isFetchTransportError(error)) {
              suffixMiss = true;
              break;
            }
            const retryableError = stalled || isFetchTransportError(error);
            if (retryableError && canRetry()) {
              retryDelayMs = computeReadRetryDelayMs(attempt);
            } else {
              throw error;
            }
          } finally {
            clearStall();
            controller.signal.removeEventListener('abort', onReadAbort);
          }

          if (retryDelayMs !== null) {
            const boundedWait = deadlineMs !== undefined
              ? Math.min(retryDelayMs, Math.max(0, deadlineMs - Date.now() - 25))
              : retryDelayMs;
            await sleepAbortable(boundedWait, controller.signal);
          }
        }

        if (suffixMiss && i < this.suffixes.length - 1) {
          continue;
        }
        if (suffixMiss) {
          this.logger?.({
            timestamp: Date.now(),
            operation: 'get',
            server: this.serverUrl,
            hash: hashHex,
            success: false,
            error: '404',
          });
          return BLOB_NO_RESULT;
        }
      }
      return BLOB_NO_RESULT;
    } catch (error) {
      if (!outerSignal?.aborted) {
        const message = error instanceof Error ? error.message : 'Network error';
        if (!message.includes(this.serverUrl)) {
          this.logger?.({
            timestamp: Date.now(),
            operation: 'get',
            server: this.serverUrl,
            hash: hashHex,
            success: false,
            error: message,
          });
        }
      }
      throw error;
    } finally {
      if (timeoutId !== undefined) clearTimeout(timeoutId);
      if (outerSignal) outerSignal.removeEventListener('abort', onOuterAbort);
    }
  }
}
