import {
  BLOB_MAX_BYTES,
  toHex,
  type Hash,
  type Store,
} from '@hashtree/core';
import type { BlobRouter, BlobRouterResult } from './blobRouter.js';

export interface RoutedStoreConfig {
  /** Primary local cache store that owns mutations (put/has/delete) and local hits. */
  primary: Store;
  /** Default adaptive router used for remote/peer reads on cache misses. */
  router: BlobRouter;
  /** Upper bound for writing routed hits back into `primary` (defaults to `BLOB_MAX_BYTES`). */
  maxCacheBytes?: number;
  /** Optional default request timeout in ms (defaults to router's configured timeout). */
  requestTimeoutMs?: number;
  /** Optional per-request attempt budget forwarded to the router. */
  attemptBudget?: number;
}

export interface RoutedStoreReadOptions {
  signal?: AbortSignal;
  maxBytes?: number;
  expectedBytes?: number;
  onChunk?: (bytes: number) => void;
  htl?: number;
  preferredRouteIds?: readonly string[];
  allowedRouteIds?: readonly string[];
  /** Override the router for this single read (e.g. scoped author mirrors). */
  router?: BlobRouter;
  /** Optional extra coalescing key distinguishing scoped routers. */
  scopeKey?: string;
}

interface SharedRead {
  readers: number;
  several: boolean;
  loaded: number;
  listeners: Set<(bytes: number) => void>;
  stop: AbortController;
  result: Promise<BlobRouterResult | null>;
}

interface VerifiedPutStore extends Store {
  putVerified?: (hash: Hash, data: Uint8Array) => Promise<boolean>;
}

const routerKeys = new WeakMap<BlobRouter, number>();
let nextRouterKey = 1;

function routerIdentity(router: BlobRouter): number {
  let id = routerKeys.get(router);
  if (id === undefined) {
    id = nextRouterKey++;
    routerKeys.set(router, id);
  }
  return id;
}

function writeCacheBestEffort(primary: Store, hash: Hash, data: Uint8Array): void {
  const verifiedStore = primary as VerifiedPutStore;
  const write = typeof verifiedStore.putVerified === 'function'
    ? verifiedStore.putVerified(hash, data)
    : primary.put(hash, data);
  void Promise.resolve(write).catch(() => {});
}

/**
 * Normal `Store` facade for application-owned local storage + routed multi-adapter reads
 * (mirroring Rust `hashtree_network::RoutedStore`).
 *
 * - Reads check `primary` first, then coalesce concurrent misses across callers onto one
 *   `BlobRouter` fetch, aborting only when every caller leaves.
 * - Verified hits are written back into `primary` up to `maxCacheBytes`.
 * - Mutations (`put`, `has`, `delete`) stay owned by `primary`.
 */
export class RoutedStore implements Store {
  readonly primary: Store;
  readonly router: BlobRouter;
  private readonly maxCacheBytes: number;
  private readonly requestTimeoutMs?: number;
  private readonly attemptBudget?: number;
  private readonly inFlight = new Map<string, SharedRead>();

  constructor(config: RoutedStoreConfig) {
    this.primary = config.primary;
    this.router = config.router;
    const maxCacheBytes = config.maxCacheBytes ?? BLOB_MAX_BYTES;
    if (!Number.isSafeInteger(maxCacheBytes) || maxCacheBytes < 0) {
      throw new RangeError('RoutedStore maxCacheBytes must be a non-negative integer');
    }
    this.maxCacheBytes = maxCacheBytes;
    if (
      config.requestTimeoutMs !== undefined
      && (!Number.isFinite(config.requestTimeoutMs) || config.requestTimeoutMs < 1)
    ) {
      throw new RangeError('RoutedStore requestTimeoutMs must be at least 1ms');
    }
    this.requestTimeoutMs = config.requestTimeoutMs;
    if (
      config.attemptBudget !== undefined
      && (!Number.isSafeInteger(config.attemptBudget) || config.attemptBudget < 1)
    ) {
      throw new RangeError('RoutedStore attemptBudget must be an integer of at least 1');
    }
    this.attemptBudget = config.attemptBudget;
  }

  async get(hash: Hash): Promise<Uint8Array | null> {
    return this.read(hash);
  }

  has(hash: Hash): Promise<boolean> {
    return this.primary.has(hash);
  }

  put(hash: Hash, data: Uint8Array): Promise<boolean> {
    return this.primary.put(hash, data);
  }

  delete(hash: Hash): Promise<boolean> {
    return this.primary.delete(hash);
  }

  async read(hash: Hash, options: RoutedStoreReadOptions = {}): Promise<Uint8Array | null> {
    const res = await this.readDetailed(hash, options);
    return res ? res.data : null;
  }

  async readDetailed(
    hash: Hash,
    options: RoutedStoreReadOptions = {},
  ): Promise<BlobRouterResult | null> {
    const signal = options.signal;
    signal?.throwIfAborted();
    const limit = options.maxBytes ?? BLOB_MAX_BYTES;
    if (!Number.isSafeInteger(limit) || limit < 0) {
      throw new RangeError('RoutedStore maxBytes must be a non-negative integer');
    }

    try {
      const cached = await this.primary.get(hash);
      if (cached && cached.byteLength > 0 && cached.byteLength <= limit) {
        options.onChunk?.(cached.byteLength);
        return { data: cached, routeId: 'cache' };
      }
    } catch {
      /* Cache read is best-effort. */
    }

    signal?.throwIfAborted();
    const router = options.router ?? this.router;
    const key = [
      toHex(hash),
      limit,
      options.htl ?? '',
      options.scopeKey ?? `${router.id}#${routerIdentity(router)}`,
      options.preferredRouteIds?.join(',') ?? '',
      options.allowedRouteIds?.join(',') ?? '',
    ].join('|');

    let shared = this.inFlight.get(key);
    if (shared) {
      shared.several = true;
    } else {
      const listeners = new Set<(bytes: number) => void>();
      const stop = new AbortController();
      const started: SharedRead = {
        readers: 0,
        several: false,
        loaded: 0,
        listeners,
        stop,
        result: this.fetchRouted(
          router,
          hash,
          limit,
          stop.signal,
          (bytes) => {
            started.loaded += bytes;
            for (const listener of listeners) listener(bytes);
          },
          options,
        ).finally(() => {
          if (this.inFlight.get(key) === started) this.inFlight.delete(key);
        }),
      };
      // Prevent unhandled rejection when every caller leaves early.
      started.result.catch(() => {});
      this.inFlight.set(key, started);
      shared = started;
    }

    shared.readers += 1;
    if (options.onChunk) {
      if (shared.loaded > 0) options.onChunk(shared.loaded);
      shared.listeners.add(options.onChunk);
    }

    let onAbort: (() => void) | undefined;
    try {
      const result = signal
        ? await Promise.race([
          shared.result,
          new Promise<never>((_, reject) => {
            onAbort = () => reject(
              signal.reason instanceof Error
                ? signal.reason
                : new DOMException('Routed read aborted', 'AbortError'),
            );
            if (signal.aborted) onAbort();
            else signal.addEventListener('abort', onAbort, { once: true });
          }),
        ])
        : await shared.result;

      if (!result) return null;
      return {
        routeId: result.routeId,
        data: shared.several ? result.data.slice() : result.data,
      };
    } finally {
      if (onAbort && signal) signal.removeEventListener('abort', onAbort);
      if (options.onChunk) shared.listeners.delete(options.onChunk);
      if (--shared.readers === 0) {
        if (this.inFlight.get(key) === shared) this.inFlight.delete(key);
        shared.stop.abort(new DOMException('No active readers remain for this block', 'AbortError'));
      }
    }
  }

  private async fetchRouted(
    router: BlobRouter,
    hash: Hash,
    limit: number,
    signal: AbortSignal,
    onChunk: (bytes: number) => void,
    options: RoutedStoreReadOptions,
  ): Promise<BlobRouterResult | null> {
    const expectedBytes = options.expectedBytes ?? Math.min(limit, this.maxCacheBytes || limit);
    const context = this.requestTimeoutMs !== undefined || this.attemptBudget !== undefined
      ? {
        signal,
        deadlineMs: Date.now() + (this.requestTimeoutMs ?? 60_000),
        attemptBudget: this.attemptBudget ?? 20,
      }
      : {
        signal,
        deadlineMs: Date.now() + 60_000,
        attemptBudget: 20,
      };
    const result = await router.getDetailed(hash, {
      htl: options.htl,
      preferredRouteIds: options.preferredRouteIds,
      allowedRouteIds: options.allowedRouteIds,
      maxBytes: limit,
      expectedBytes,
      onChunk,
      context,
    });
    if (!result || result.data.byteLength <= 0 || result.data.byteLength > limit) {
      return null;
    }
    if (result.data.byteLength <= this.maxCacheBytes) {
      writeCacheBestEffort(this.primary, hash, result.data);
    }
    return result;
  }
}
