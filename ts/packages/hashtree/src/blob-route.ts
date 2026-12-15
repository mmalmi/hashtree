import { sha256 } from './hash.js';
import { hashEquals, toHex, type Hash, type Store } from './types.js';

/** Native-compatible upper bound for routed blob data. */
export const BLOB_MAX_BYTES = 16 * 1024 * 1024;

/** Native-compatible upper bound for a Hashtree blob route request. */
export const BLOB_MAX_HTL = 10;

/** Native-compatible default for an explicitly configured remote route. */
export const BLOB_DEFAULT_HTL = 10;

export interface BlobRequest {
  hash: Hash;
  htl: number;
}

export type BlobReply =
  | { type: 'data'; data: Uint8Array }
  | { type: 'no-result' };

/** Process-local limits supplied by an outer router to one opaque route. */
export interface BlobRouteContext {
  signal: AbortSignal;
  deadlineMs: number;
  attemptBudget: number;
  /** Optional per-request upper bound on blob byte length (clamped to BLOB_MAX_BYTES). */
  maxBytes?: number;
  /** Optional expected blob byte length for size-aware latency/bandwidth routing. */
  expectedBytes?: number;
  /** Optional progress callback reporting incremental downloaded byte deltas. */
  onChunk?: (bytes: number) => void;
}

export interface BlobRoute {
  id: string;
  groupId?: string;
  /**
   * Optional fallback tier (defaults to 0). Lower-tier routes are always tried
   * before higher-tier routes, and higher-tier routes only launch once every
   * lower-tier route finishes without data.
   */
  tier?: number;
  isAvailable?: () => boolean;
  read(request: BlobRequest, context?: BlobRouteContext): Promise<BlobReply>;
}

export const BLOB_NO_RESULT: BlobReply = Object.freeze({ type: 'no-result' });

export function createBlobRequest(hash: Hash, htl = BLOB_DEFAULT_HTL): BlobRequest {
  if (!Number.isInteger(htl) || htl < 0 || htl > BLOB_MAX_HTL) {
    throw new RangeError(`Blob request HTL must be an integer from 0 to ${BLOB_MAX_HTL}`);
  }
  return { hash, htl };
}

export function blobData(data: Uint8Array): BlobReply {
  return { type: 'data', data };
}

export function blobReplyFromNullable(data: Uint8Array | null | undefined): BlobReply {
  return data === null || data === undefined ? BLOB_NO_RESULT : blobData(data);
}

const verifiedBlobHashes = new WeakMap<Uint8Array, string | Hash>();

/**
 * Record a freshly allocated, SHA-256-verified buffer so a downstream
 * `verifyBlobData` call in the same trusted read pipeline can consume it once
 * without copying and hashing the exact same bytes a second time.
 */
export function markVerifiedBlobData(hash: string | Hash, data: Uint8Array): Uint8Array {
  if (data.byteLength <= BLOB_MAX_BYTES) {
    verifiedBlobHashes.set(data, typeof hash === 'string' ? hash : new Uint8Array(hash));
  }
  return data;
}

/** Copy and verify data before it crosses a blob-routing trust boundary. */
export async function verifyBlobData(
  expectedHash: Hash,
  data: Uint8Array,
  routeId: string,
  expectedHex?: string,
  maxBytes?: number,
): Promise<Uint8Array> {
  let limit = BLOB_MAX_BYTES;
  if (maxBytes !== undefined) {
    if (!Number.isSafeInteger(maxBytes) || maxBytes < 0) {
      throw new RangeError('Blob maxBytes must be a non-negative integer');
    }
    limit = Math.min(BLOB_MAX_BYTES, maxBytes);
  }
  if (data.byteLength > limit) {
    throw new Error(
      `Blob route ${routeId} returned ${data.byteLength} bytes, exceeding the ${limit}-byte limit`,
    );
  }
  const verified = verifiedBlobHashes.get(data);
  if (verified !== undefined) {
    const matches = typeof verified === 'string'
      ? verified === (expectedHex ?? toHex(expectedHash))
      : hashEquals(verified, expectedHash);
    if (matches) {
      // One-shot token: consume so external mutation cannot bypass future verification.
      verifiedBlobHashes.delete(data);
      return data;
    }
  }
  // Buffer.slice() aliases memory, so construct a plain Uint8Array copy.
  const stableData = new Uint8Array(data);
  if (!hashEquals(await sha256(stableData), expectedHash)) {
    throw new Error(`Blob route ${routeId} returned content with the wrong hash`);
  }
  return stableData;
}

/** A terminal route that performs one lookup and does not interpret HTL. */
export class StoreBlobRoute implements BlobRoute {
  constructor(
    readonly id: string,
    private readonly store: Store,
    readonly groupId?: string,
    readonly tier?: number,
  ) {
    if (!id) throw new Error('Blob route identity must not be empty');
  }

  /** Check whether this route reads directly from the given store instance. */
  usesStore(store: Store): boolean {
    return this.store === store;
  }

  async read(request: BlobRequest, context?: BlobRouteContext): Promise<BlobReply> {
    const data = await this.store.get(request.hash);
    if (data === null) {
      return BLOB_NO_RESULT;
    }
    const verified = await verifyBlobData(request.hash, data, this.id, undefined, context?.maxBytes);
    if (verified.byteLength > 0) {
      context?.onChunk?.(verified.byteLength);
    }
    return blobData(markVerifiedBlobData(request.hash, verified));
  }
}
