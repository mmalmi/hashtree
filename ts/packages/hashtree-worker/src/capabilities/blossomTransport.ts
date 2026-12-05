import {
  BlossomStore,
  type BlossomSigner,
  type BlossomUploadCallback,
  fromHex,
} from '@hashtree/core';
import { finalizeEvent, generateSecretKey } from 'nostr-tools/pure';
import type { BlossomServerConfig } from '../protocol.js';
import {
  BlossomBandwidthTracker,
  type BlossomBandwidthStats,
  type BlossomBandwidthUpdateHandler,
} from './blossomBandwidthTracker.js';
import { copyBlobBytes } from '../inFlightReads.js';

export const DEFAULT_BLOSSOM_SERVERS: BlossomServerConfig[] = [];

const MAX_CONCURRENT_READ_FETCHES = 32;
const MAX_CONCURRENT_HEAD_FETCHES = 64;
const DEFAULT_FETCH_TIMEOUT_MS = 6_000;

let activeReadFetches = 0;
const pendingReadFetchWaiters: Array<{ start: () => void; cancelled: boolean }> = [];
let activeHeadFetches = 0;
const pendingHeadFetchWaiters: Array<() => void> = [];

export type {
  BlossomBandwidthServerStats,
  BlossomBandwidthStats,
  BlossomBandwidthUpdateHandler,
} from './blossomBandwidthTracker.js';

function normalizeServerUrl(url: string): string {
  return url.replace(/\/+$/, '');
}

function normalizeServers(servers: BlossomServerConfig[] | undefined): BlossomServerConfig[] {
  const source = servers && servers.length > 0 ? servers : DEFAULT_BLOSSOM_SERVERS;
  const unique = new Map<string, BlossomServerConfig>();
  for (const server of source) {
    const url = normalizeServerUrl(server.url.trim());
    if (!url) continue;
    unique.set(url, {
      url,
      read: server.read ?? true,
      write: server.write ?? false,
      ...(server.preferBatchReads === true ? { preferBatchReads: true } : {}),
    });
  }
  return Array.from(unique.values());
}

function createEphemeralSigner(): BlossomSigner {
  const secretKey = generateSecretKey();
  return async (template) => {
    const event = finalizeEvent({
      ...template,
      kind: template.kind as 24242,
      created_at: template.created_at,
      content: template.content,
      tags: template.tags,
    }, secretKey);
    return {
      kind: event.kind,
      created_at: event.created_at,
      content: event.content,
      tags: event.tags,
      pubkey: event.pubkey,
      id: event.id,
      sig: event.sig,
    };
  };
}

function releaseReadFetchSlot(): void {
  activeReadFetches = Math.max(0, activeReadFetches - 1);
  while (pendingReadFetchWaiters.length > 0) {
    const next = pendingReadFetchWaiters.shift()!;
    if (!next.cancelled) {
      next.start();
      return;
    }
  }
}

function abortError(signal?: AbortSignal): Error {
  return signal?.reason instanceof Error
    ? signal.reason
    : new DOMException('Blossom read aborted', 'AbortError');
}

function withReadFetchSlot<T>(
  loader: () => Promise<T>,
  signal?: AbortSignal,
): Promise<T> {
  if (signal?.aborted) {
    return Promise.reject(abortError(signal));
  }
  return new Promise<T>((resolve, reject) => {
    let entry: { start: () => void; cancelled: boolean } | null = null;
    const onAbortWhileQueued = () => {
      if (entry && !entry.cancelled) {
        entry.cancelled = true;
        reject(abortError(signal));
      }
    };
    const start = () => {
      signal?.removeEventListener('abort', onAbortWhileQueued);
      if (signal?.aborted) {
        reject(abortError(signal));
        return;
      }
      activeReadFetches += 1;
      let pending: Promise<T>;
      try {
        pending = loader();
      } catch (error) {
        releaseReadFetchSlot();
        reject(error);
        return;
      }

      pending
        .then(resolve, reject)
        .finally(() => {
          releaseReadFetchSlot();
        });
    };

    if (activeReadFetches < MAX_CONCURRENT_READ_FETCHES) {
      start();
      return;
    }

    entry = { start, cancelled: false };
    pendingReadFetchWaiters.push(entry);
    signal?.addEventListener('abort', onAbortWhileQueued, { once: true });
  });
}

function withHeadFetchSlot<T>(loader: () => Promise<T>): Promise<T> {
  return new Promise<T>((resolve, reject) => {
    const start = () => {
      activeHeadFetches += 1;
      Promise.resolve()
        .then(loader)
        .then(resolve, reject)
        .finally(() => {
          activeHeadFetches = Math.max(0, activeHeadFetches - 1);
          pendingHeadFetchWaiters.shift()?.();
        });
    };
    if (activeHeadFetches < MAX_CONCURRENT_HEAD_FETCHES) {
      start();
      return;
    }
    pendingHeadFetchWaiters.push(start);
  });
}

interface SharedBlossomFetch {
  controller: AbortController;
  waiters: Set<{
    resolve: (data: Uint8Array | null) => void;
    reject: (error: unknown) => void;
    cleanup: () => void;
  }>;
}

export class BlossomTransport {
  private servers: BlossomServerConfig[];
  private readonly signer: BlossomSigner;
  private readonly bandwidthTracker: BlossomBandwidthTracker;
  private readonly inflightFetches = new Map<string, SharedBlossomFetch>();
  private readonly fetchTimeoutMs: number;
  private store: BlossomStore;

  constructor(
    servers?: BlossomServerConfig[],
    onBandwidthUpdate?: BlossomBandwidthUpdateHandler,
    fetchTimeoutMs = DEFAULT_FETCH_TIMEOUT_MS,
  ) {
    this.servers = normalizeServers(servers);
    this.signer = createEphemeralSigner();
    this.bandwidthTracker = new BlossomBandwidthTracker(onBandwidthUpdate);
    this.fetchTimeoutMs = fetchTimeoutMs;
    this.store = this.createStore(this.servers);
  }

  setServers(servers: BlossomServerConfig[]): void {
    this.servers = normalizeServers(servers);
    this.store = this.createStore(this.servers);
  }

  getServers(): BlossomServerConfig[] {
    return this.servers;
  }

  getReadServers(): BlossomServerConfig[] {
    return this.servers.filter((server) => server.read !== false);
  }

  getWriteServers(): BlossomServerConfig[] {
    return this.servers.filter(server => !!server.write);
  }

  getBandwidthStats(): BlossomBandwidthStats {
    return this.bandwidthTracker.getStats();
  }

  private createStore(servers: BlossomServerConfig[], onUploadProgress?: BlossomUploadCallback): BlossomStore {
    return new BlossomStore({
      servers,
      signer: this.signer,
      getTimeoutMs: this.fetchTimeoutMs,
      onUploadProgress,
      logger: (entry) => {
        this.bandwidthTracker.apply(entry);
      },
    });
  }

  createUploadStore(onUploadProgress?: BlossomUploadCallback): BlossomStore {
    return this.createStore(this.servers, onUploadProgress);
  }

  async upload(
    hashHex: string,
    data: Uint8Array,
    _mimeType?: string,
    onUploadProgress?: BlossomUploadCallback
  ): Promise<void> {
    if (!this.servers.some(server => server.write)) return;
    const uploadMimeType = 'application/octet-stream';
    if (onUploadProgress) {
      const store = this.createStore(this.servers, onUploadProgress);
      await store.put(fromHex(hashHex), data, uploadMimeType);
      return;
    }

    await this.store.put(fromHex(hashHex), data, uploadMimeType);
  }

  fetch(hashHex: string, signal?: AbortSignal): Promise<Uint8Array | null> {
    return this.readShared(
      hashHex,
      (sharedSignal) => this.fetchInternal((s) => this.store.get(fromHex(hashHex), s), sharedSignal),
      signal,
    );
  }

  async fetchFromServer(hashHex: string, serverUrl: string, signal?: AbortSignal): Promise<Uint8Array | null> {
    const normalizedServerUrl = normalizeServerUrl(serverUrl.trim());
    if (!normalizedServerUrl) {
      return null;
    }
    return await this.readShared(
      `${normalizedServerUrl}::${hashHex}`,
      (sharedSignal) => this.fetchInternal((s) => (
        this.store as BlossomStore & {
          getFromServers(
            hash: ReturnType<typeof fromHex>,
            serverUrls: readonly string[],
            signal?: AbortSignal,
          ): Promise<Uint8Array | null>;
        }
      ).getFromServers(fromHex(hashHex), [normalizedServerUrl], s), sharedSignal),
      signal,
    );
  }

  async stat(hashHex: string): Promise<{ size: number | null } | null> {
    if (!/^[0-9a-f]{64}$/i.test(hashHex)) {
      return null;
    }
    const normalizedHashHex = hashHex.toLowerCase();
    for (const server of this.getReadServers()) {
      if (this.store.isReadServerInBackoff(server.url)) {
        continue;
      }
      try {
        const response = await withHeadFetchSlot(async () => await fetch(
          `${server.url}/${normalizedHashHex}.bin`,
          { method: 'HEAD', credentials: 'omit', signal: AbortSignal.timeout(this.fetchTimeoutMs) },
        ));
        if (!response.ok) {
          continue;
        }
        const contentLength = Number(response.headers.get('content-length'));
        return {
          size: Number.isFinite(contentLength) && contentLength >= 0 ? contentLength : null,
        };
      } catch {
        continue;
      }
    }
    return null;
  }

  private readShared(
    key: string,
    load: (signal: AbortSignal) => Promise<Uint8Array | null>,
    callerSignal?: AbortSignal,
  ): Promise<Uint8Array | null> {
    if (callerSignal?.aborted) {
      return Promise.reject(abortError(callerSignal));
    }
    return new Promise<Uint8Array | null>((resolve, reject) => {
      let entry = this.inflightFetches.get(key);
      let isStarter = false;
      if (!entry) {
        entry = {
          controller: new AbortController(),
          waiters: new Set(),
        };
        this.inflightFetches.set(key, entry);
        isStarter = true;
      }
      const target = entry;
      const waiter = {
        resolve,
        reject,
        cleanup: () => {
          callerSignal?.removeEventListener('abort', onCallerAbort);
        },
      };
      const onCallerAbort = () => {
        if (!target.waiters.delete(waiter)) return;
        waiter.cleanup();
        if (target.waiters.size === 0) {
          if (this.inflightFetches.get(key) === target) {
            this.inflightFetches.delete(key);
          }
          if (!target.controller.signal.aborted) {
            target.controller.abort(abortError(callerSignal));
          }
        }
        reject(abortError(callerSignal));
      };
      target.waiters.add(waiter);
      callerSignal?.addEventListener('abort', onCallerAbort, { once: true });

      if (!isStarter) return;

      let pending: Promise<Uint8Array | null>;
      try {
        pending = load(target.controller.signal);
      } catch (error) {
        pending = Promise.reject(error);
      }

      pending.then(
        (value) => {
          if (this.inflightFetches.get(key) === target) {
            this.inflightFetches.delete(key);
          }
          const waiters = [...target.waiters];
          target.waiters.clear();
          waiters.forEach((w, index) => {
            w.cleanup();
            try {
              w.resolve(index === 0 ? value : copyBlobBytes(value));
            } catch (error) {
              w.reject(error);
            }
          });
        },
        (error: unknown) => {
          if (this.inflightFetches.get(key) === target) {
            this.inflightFetches.delete(key);
          }
          const waiters = [...target.waiters];
          target.waiters.clear();
          for (const w of waiters) {
            w.cleanup();
            w.reject(error);
          }
        },
      );
    });
  }

  private fetchInternal(
    loader: (signal: AbortSignal) => Promise<Uint8Array | null>,
    callerSignal?: AbortSignal,
  ): Promise<Uint8Array | null> {
    return withReadFetchSlot(() => new Promise<Uint8Array | null>((resolve, reject) => {
      if (callerSignal?.aborted) {
        reject(abortError(callerSignal));
        return;
      }
      let settled = false;
      const controller = new AbortController();
      const onCallerAbort = () => {
        if (!controller.signal.aborted) {
          controller.abort(abortError(callerSignal));
        }
        if (settled) return;
        settled = true;
        clearTimeout(timeoutId);
        reject(abortError(callerSignal));
      };
      callerSignal?.addEventListener('abort', onCallerAbort, { once: true });
      const timeoutId = setTimeout(() => {
        const timeoutError = new Error(`Blossom read timed out after ${this.fetchTimeoutMs}ms`);
        if (!controller.signal.aborted) {
          controller.abort(timeoutError);
        }
        if (settled) return;
        settled = true;
        callerSignal?.removeEventListener('abort', onCallerAbort);
        reject(timeoutError);
      }, this.fetchTimeoutMs);

      loader(controller.signal)
        .then((data) => {
          if (settled) return;
          settled = true;
          clearTimeout(timeoutId);
          callerSignal?.removeEventListener('abort', onCallerAbort);
          resolve(data);
        })
        .catch((error) => {
          if (settled) return;
          settled = true;
          clearTimeout(timeoutId);
          callerSignal?.removeEventListener('abort', onCallerAbort);
          reject(error);
        });
    }), callerSignal);
  }
}
