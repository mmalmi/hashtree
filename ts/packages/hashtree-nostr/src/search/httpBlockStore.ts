import { hashEquals, markVerifiedBlobData, sha256, toHex, type Hash, type Store } from '@hashtree/core';

const DEFAULT_TIMEOUT_MS = 30_000;
const BATCH_TIMEOUT_MS = 120_000;
const DEFAULT_RETRY_DELAYS_MS = [250, 1_000, 4_000] as const;
const RETRYABLE_STATUS_CODES = new Set([429, 500, 502, 503, 504]);
const BINARY_BATCH_UPLOAD_MAGIC = new Uint8Array([0x48, 0x54, 0x42, 0x42, 0x56, 0x31, 0x00, 0x00]); // "HTBBV1\0\0"
const MAX_UPLOAD_CHECK_HASHES = 10_000;
const UTF8_ENCODER = new TextEncoder();

export interface HttpBlockStoreCredentials {
  username: string;
  password: string;
}

export interface HttpBlockStoreBatchPutResult {
  stored: number;
  inserted: number;
  bytes: number;
}

interface InFlightHttpGet {
  waiters: number;
  promise: Promise<Uint8Array | null>;
}

/** Parse either a JSON credentials object or Hashtree's username:password auth.cookie. */
export function parseHttpBlockStoreCredentials(raw: string): HttpBlockStoreCredentials {
  const value = raw.trim();
  if (!value) {
    throw new Error('Invalid Hashtree store credentials file');
  }

  if (value.startsWith('{')) {
    let parsed: unknown;
    try {
      parsed = JSON.parse(value);
    } catch {
      throw new Error('Invalid Hashtree store credentials file');
    }
    if (typeof parsed !== 'object' || parsed === null) {
      throw new Error('Invalid Hashtree store credentials file');
    }
    const credentials = parsed as Record<string, unknown>;
    if (typeof credentials.username !== 'string' || typeof credentials.password !== 'string') {
      throw new Error('Invalid Hashtree store credentials file');
    }
    const result = { username: credentials.username, password: credentials.password };
    validateCredentials(result);
    return result;
  }

  const parts = value.split(':');
  if (parts.length !== 2) {
    throw new Error('Invalid Hashtree store credentials file');
  }
  const result = { username: parts[0]!, password: parts[1]! };
  validateCredentials(result);
  return result;
}

export interface HttpBlockStoreOptions {
  credentials: HttpBlockStoreCredentials;
  fetch?: typeof fetch;
  retryDelaysMs?: readonly number[];
  timeoutMs?: number;
}

function cancelBody(response: Response): void {
  void response.body?.cancel?.().catch(() => undefined);
}

/**
 * Universal (browser & Node) Store adapter for a Hashtree daemon's /__iris/store
 * endpoints, supporting single-blob operations as well as batched presence checks
 * (POST /__iris/store/check) and HTBBV1 binary batch writes (POST /__iris/store/batch).
 */
export class HttpBlockStore implements Store {
  private readonly baseUrl: string;
  private readonly authorization: string;
  private readonly fetchImpl: typeof fetch;
  private readonly retryDelaysMs: readonly number[];
  private readonly timeoutMs: number;
  private readonly inFlightGets = new Map<string, InFlightHttpGet>();
  private checkManySupported = true;
  private putBatchSupported = true;

  constructor(baseUrl: string, options: HttpBlockStoreOptions) {
    const url = new URL(baseUrl);
    if ((url.protocol !== 'http:' && url.protocol !== 'https:')
      || url.username
      || url.password
      || url.search
      || url.hash) {
      throw new Error('Hashtree store URL must be an HTTP(S) URL without credentials or query');
    }
    validateCredentials(options.credentials);
    this.baseUrl = url.toString().replace(/\/$/, '');
    this.authorization = `Basic ${encodeBase64Utf8(`${options.credentials.username}:${options.credentials.password}`)}`;
    this.fetchImpl = options.fetch ?? fetch;
    this.retryDelaysMs = (options.retryDelaysMs ?? DEFAULT_RETRY_DELAYS_MS)
      .map((delay) => nonNegativeInteger(delay, 'retry delay'));
    this.timeoutMs = positiveInteger(options.timeoutMs ?? DEFAULT_TIMEOUT_MS, 'timeoutMs');
  }

  async put(hash: Hash, data: Uint8Array): Promise<boolean> {
    const expected = toHex(hash);
    if (!hashEquals(await sha256(data), hash)) {
      throw new Error(`Refusing Hashtree block with hash mismatch: ${expected}`);
    }
    const body: BodyInit = data.buffer instanceof ArrayBuffer
      ? (data as unknown as BodyInit)
      : new Uint8Array(data);
    const response = await this.request(expected, {
      method: 'PUT',
      headers: {
        authorization: this.authorization,
        'content-type': 'application/octet-stream',
      },
      body,
    });
    if (response.status !== 200 && response.status !== 201) {
      cancelBody(response);
      throw statusError('PUT', response.status);
    }
    const result = await parsePutResponse(response);
    if (result.hash !== expected || result.stored !== true) {
      throw new Error('Hashtree store PUT returned an invalid acknowledgement');
    }
    return response.status === 201;
  }

  async get(hash: Hash): Promise<Uint8Array | null> {
    const expected = toHex(hash);
    let entry = this.inFlightGets.get(expected);
    if (!entry) {
      const created: InFlightHttpGet = {
        waiters: 1,
        promise: Promise.resolve(null),
      };
      created.promise = (async () => {
        try {
          return await this.fetchVerifiedBlob(hash, expected);
        } finally {
          if (this.inFlightGets.get(expected) === created) {
            this.inFlightGets.delete(expected);
          }
        }
      })();
      this.inFlightGets.set(expected, created);
      entry = created;
    } else {
      entry.waiters += 1;
    }

    const data = await entry.promise;
    if (!data) {
      return null;
    }
    const out = entry.waiters > 1 ? new Uint8Array(data) : data;
    return markVerifiedBlobData(hash, out);
  }

  private async fetchVerifiedBlob(hash: Hash, expected: string): Promise<Uint8Array | null> {
    const response = await this.request(expected);
    if (response.status === 404) {
      cancelBody(response);
      return null;
    }
    if (response.status !== 200) {
      cancelBody(response);
      throw statusError('GET', response.status);
    }
    const data = new Uint8Array(await response.arrayBuffer());
    if (!hashEquals(await sha256(data), hash)) {
      throw new Error(`Hashtree store GET returned corrupt block: ${expected}`);
    }
    return data;
  }

  async has(hash: Hash): Promise<boolean> {
    const response = await this.request(toHex(hash), { method: 'HEAD' });
    cancelBody(response);
    if (response.status === 200) {
      return true;
    }
    if (response.status === 404) {
      return false;
    }
    throw statusError('HEAD', response.status);
  }

  async delete(hash: Hash): Promise<boolean> {
    const response = await this.request(toHex(hash), {
      method: 'DELETE',
      headers: { authorization: this.authorization },
    });
    cancelBody(response);
    if (response.status === 200) {
      return true;
    }
    if (response.status === 404) {
      return false;
    }
    throw statusError('DELETE', response.status);
  }

  /**
   * Batch-check blob presence via POST /__iris/store/check.
   * Returns null if the daemon does not support the batch check endpoint (404/405).
   */
  async checkMany(hashes: readonly Hash[]): Promise<boolean[] | null> {
    if (!this.checkManySupported) {
      return null;
    }
    if (hashes.length === 0) {
      return [];
    }
    const results: boolean[] = [];
    for (let offset = 0; offset < hashes.length; offset += MAX_UPLOAD_CHECK_HASHES) {
      const chunk = hashes.slice(offset, offset + MAX_UPLOAD_CHECK_HASHES);
      const response = await this.requestPath('/__iris/store/check', 'check', {
        method: 'POST',
        headers: {
          authorization: this.authorization,
          'content-type': 'application/json',
        },
        body: JSON.stringify({ hashes: chunk.map((h) => toHex(h)) }),
      }, Math.max(this.timeoutMs, BATCH_TIMEOUT_MS));
      if (response.status === 404 || response.status === 405) {
        cancelBody(response);
        this.checkManySupported = false;
        return null;
      }
      if (response.status !== 200) {
        cancelBody(response);
        throw statusError('POST /__iris/store/check', response.status);
      }
      const payload = await parseCheckResponse(response);
      if (payload.count !== chunk.length || typeof payload.present !== 'string') {
        throw new Error('Hashtree store batch check returned an invalid response');
      }
      const bytes = decodeBase64(payload.present);
      for (let i = 0; i < chunk.length; i += 1) {
        const byte = bytes[i >> 3] ?? 0;
        results.push((byte & (1 << (i & 7))) !== 0);
      }
    }
    return results;
  }

  /**
   * Store a batch of hash-verified blobs in a single daemon storage commit via
   * POST /__iris/store/batch (HTBBV1 binary framing).
   * Returns null if the daemon does not support the batch endpoint (404/405).
   */
  async putBatch(
    entries: ReadonlyArray<{ hash: Hash; data: Uint8Array }>,
  ): Promise<HttpBlockStoreBatchPutResult | null> {
    if (!this.putBatchSupported) {
      return null;
    }
    if (entries.length === 0) {
      return { stored: 0, inserted: 0, bytes: 0 };
    }
    const verified = await Promise.all(entries.map(async ({ hash, data }) => ({
      hash,
      valid: hashEquals(await sha256(data), hash),
    })));
    for (const item of verified) {
      if (!item.valid) {
        throw new Error(`Refusing Hashtree block with hash mismatch: ${toHex(item.hash)}`);
      }
    }
    let totalBodyBytes = BINARY_BATCH_UPLOAD_MAGIC.length + 4;
    for (const { data } of entries) {
      totalBodyBytes += 32 + 2 + 8 + data.byteLength;
    }
    const body = new Uint8Array(totalBodyBytes);
    const view = new DataView(body.buffer, body.byteOffset, body.byteLength);
    let offset = 0;
    body.set(BINARY_BATCH_UPLOAD_MAGIC, offset);
    offset += BINARY_BATCH_UPLOAD_MAGIC.length;
    view.setUint32(offset, entries.length, false);
    offset += 4;
    for (const { hash, data } of entries) {
      body.set(hash, offset);
      offset += 32;
      view.setUint16(offset, 0, false);
      offset += 2;
      view.setBigUint64(offset, BigInt(data.byteLength), false);
      offset += 8;
      body.set(data, offset);
      offset += data.byteLength;
    }

    const response = await this.requestPath('/__iris/store/batch', 'batch', {
      method: 'POST',
      headers: {
        authorization: this.authorization,
        'content-type': 'application/octet-stream',
      },
      body: body.buffer,
    }, Math.max(this.timeoutMs, BATCH_TIMEOUT_MS));
    if (response.status === 404 || response.status === 405) {
      cancelBody(response);
      this.putBatchSupported = false;
      return null;
    }
    if (response.status !== 200) {
      cancelBody(response);
      throw statusError('POST /__iris/store/batch', response.status);
    }
    const result = await parseBatchPutResponse(response);
    if (result.stored !== entries.length
      || typeof result.inserted !== 'number'
      || typeof result.bytes !== 'number') {
      throw new Error('Hashtree store batch PUT returned an invalid acknowledgement');
    }
    return { stored: result.stored, inserted: result.inserted, bytes: result.bytes };
  }

  private async request(hash: string, init: RequestInit = {}): Promise<Response> {
    return await this.requestPath(`/__iris/store/${hash}`, hash, init, this.timeoutMs);
  }

  private async requestPath(
    path: string,
    label: string,
    init: RequestInit,
    timeoutMs: number,
  ): Promise<Response> {
    const url = `${this.baseUrl}${path}`;
    const method = init.method ?? 'GET';
    for (let attempt = 0; ; attempt += 1) {
      try {
        const response = await this.fetchImpl(url, {
          ...init,
          signal: AbortSignal.timeout(timeoutMs),
        });
        const delay = this.retryDelaysMs[attempt];
        if (!RETRYABLE_STATUS_CODES.has(response.status) || delay === undefined) {
          return response;
        }
        cancelBody(response);
        await sleep(delay);
      } catch (error) {
        const delay = this.retryDelaysMs[attempt];
        if (!isRetryableRequestError(error)) {
          throw error;
        }
        if (delay === undefined) {
          throw new Error(
            `Hashtree store ${method} ${label} failed after ${attempt + 1} attempts `
            + `(${timeoutMs}ms timeout): ${requestErrorName(error)}`,
            { cause: error },
          );
        }
        await sleep(delay);
      }
    }
  }
}

function encodeBase64Utf8(input: string): string {
  const bytes = UTF8_ENCODER.encode(input);
  let binary = '';
  for (const b of bytes) {
    binary += String.fromCharCode(b);
  }
  return btoa(binary);
}

function decodeBase64(input: string): Uint8Array {
  const binary = atob(input);
  const out = new Uint8Array(binary.length);
  for (let i = 0; i < binary.length; i += 1) {
    out[i] = binary.charCodeAt(i);
  }
  return out;
}

async function parsePutResponse(response: Response): Promise<{ hash?: unknown; stored?: unknown }> {
  try {
    const value: unknown = await response.json();
    return typeof value === 'object' && value !== null ? value : {};
  } catch {
    throw new Error('Hashtree store PUT returned an invalid acknowledgement');
  }
}

async function parseCheckResponse(response: Response): Promise<{ count?: unknown; present?: unknown }> {
  try {
    const value: unknown = await response.json();
    return typeof value === 'object' && value !== null ? value : {};
  } catch {
    throw new Error('Hashtree store batch check returned an invalid response');
  }
}

async function parseBatchPutResponse(
  response: Response,
): Promise<{ stored?: unknown; inserted?: unknown; bytes?: unknown }> {
  try {
    const value: unknown = await response.json();
    return typeof value === 'object' && value !== null ? value : {};
  } catch {
    throw new Error('Hashtree store batch PUT returned an invalid acknowledgement');
  }
}

function validateCredentials(credentials: HttpBlockStoreCredentials): void {
  if (!credentials.username
    || credentials.username.includes(':')
    || /[\r\n]/.test(credentials.username)
    || !credentials.password
    || /[\r\n]/.test(credentials.password)) {
    throw new Error('Invalid Hashtree store Basic-auth credentials');
  }
}

function statusError(method: string, status: number): Error {
  return new Error(`Hashtree store ${method} failed with HTTP ${status}`);
}

function positiveInteger(value: number, name: string): number {
  if (!Number.isSafeInteger(value) || value <= 0) {
    throw new Error(`Invalid Hashtree HTTP store ${name}`);
  }
  return value;
}

function nonNegativeInteger(value: number, name: string): number {
  if (!Number.isSafeInteger(value) || value < 0) {
    throw new Error(`Invalid Hashtree HTTP store ${name}`);
  }
  return value;
}

function isRetryableRequestError(error: unknown): error is Error {
  return error instanceof Error && (
    error.name === 'AbortError'
    || error.name === 'TimeoutError'
    || error instanceof TypeError
  );
}

function requestErrorName(error: Error): string {
  return error.name || error.constructor.name || 'request error';
}

function sleep(ms: number): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, ms));
}
