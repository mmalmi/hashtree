/** Object encryption suites. Legacy keys remain readable; new keys carry a suite byte. */
import { decrypt, decryptChk, encrypt, encryptChk, generateKey } from './crypto.js';

export type EncryptionMode = 'legacy-chk' | 'chk-v1' | 'rnd-v1' | 'chk-deflate-v1' | 'rnd-deflate-v1';

/** Fixed maximum uncompressed output size for compressed leaf suites (8 MiB), per hashtree-spec. */
export const MAX_COMPRESSED_CHUNK_OUTPUT = 8 * 1024 * 1024;

const COMPRESS_MIN_BYTES = 2048;
const COMPRESS_PROBE_MIN_BYTES = 64 * 1024;
const COMPRESS_PROBE_BYTES = 32 * 1024;

export interface DecryptOptions {
  /** Expected uncompressed byte length from a parent link's `s` field. */
  expectedSize?: number;
  /** Maximum uncompressed byte length allowed (clamped to MAX_COMPRESSED_CHUNK_OUTPUT). */
  maxSize?: number;
}

export function isCompressedMode(mode: EncryptionMode): boolean {
  return mode === 'chk-deflate-v1' || mode === 'rnd-deflate-v1';
}

export function isRandomizedMode(mode: EncryptionMode): boolean {
  return mode === 'rnd-v1' || mode === 'rnd-deflate-v1';
}

export function uncompressedMode(mode: EncryptionMode): EncryptionMode {
  if (mode === 'chk-deflate-v1') return 'chk-v1';
  if (mode === 'rnd-deflate-v1') return 'rnd-v1';
  return mode;
}

export function compressedMode(mode: EncryptionMode): EncryptionMode {
  if (mode === 'chk-v1' || mode === 'chk-deflate-v1') return 'chk-deflate-v1';
  if (mode === 'rnd-v1' || mode === 'rnd-deflate-v1') return 'rnd-deflate-v1';
  return mode;
}

export function encryptionMode(key: Uint8Array): EncryptionMode {
  if (!(key instanceof Uint8Array)) throw new Error('Encryption key must be bytes');
  if (key.length === 32) return 'legacy-chk';
  if (key.length !== 33) throw new Error('Encryption key must be 32 or 33 bytes');
  if (key[0] === 1) return 'chk-v1';
  if (key[0] === 2) return 'rnd-v1';
  if (key[0] === 3) return 'chk-deflate-v1';
  if (key[0] === 4) return 'rnd-deflate-v1';
  throw new Error(`Unsupported encryption suite: ${key[0]}`);
}

export function objectKeyFromHex(hex: string): Uint8Array {
  if (!/^(?:[0-9a-f]{2}){32,33}$/i.test(hex)) throw new Error('Invalid encryption key hex');
  const key = Uint8Array.from(hex.match(/../g)!, pair => Number.parseInt(pair, 16));
  encryptionMode(key);
  return key;
}

function concatBytes(chunks: Uint8Array[], total: number): Uint8Array {
  if (chunks.length === 0) return new Uint8Array(0);
  if (chunks.length === 1 && chunks[0].byteLength === total) return chunks[0];
  const out = new Uint8Array(total);
  let offset = 0;
  for (const chunk of chunks) {
    out.set(chunk, offset);
    offset += chunk.byteLength;
  }
  return out;
}

async function deflateRaw(plaintext: Uint8Array): Promise<Uint8Array> {
  if (plaintext.byteLength > MAX_COMPRESSED_CHUNK_OUTPUT) {
    throw new Error(`Chunk size ${plaintext.byteLength} exceeds max compressed chunk output ${MAX_COMPRESSED_CHUNK_OUTPUT}`);
  }
  const stream = new CompressionStream('deflate-raw');
  const writer = stream.writable.getWriter();
  const writePromise = (async () => {
    try {
      await writer.write(plaintext as Uint8Array<ArrayBuffer>);
      await writer.close();
    } catch {
      // Errors surface on the readable side.
    }
  })();

  const reader = stream.readable.getReader();
  const chunks: Uint8Array[] = [];
  let total = 0;
  try {
    while (true) {
      const { value, done } = await reader.read();
      if (done) break;
      chunks.push(value);
      total += value.byteLength;
    }
  } finally {
    reader.releaseLock();
    await writePromise;
  }
  return concatBytes(chunks, total);
}

async function inflateRawBounded(
  compressed: Uint8Array,
  maxLen: number,
  expectedLen?: number
): Promise<Uint8Array> {
  const cap = Math.min(maxLen, MAX_COMPRESSED_CHUNK_OUTPUT);
  if (expectedLen !== undefined) {
    if (!Number.isInteger(expectedLen) || expectedLen < 0 || expectedLen > cap) {
      throw new Error(`Declared uncompressed size ${expectedLen} exceeds limit ${cap}`);
    }
  }

  const stream = new DecompressionStream('deflate-raw');
  const writer = stream.writable.getWriter();
  let writeError: unknown = null;
  const writePromise = (async () => {
    try {
      await writer.write(compressed as Uint8Array<ArrayBuffer>);
      await writer.close();
    } catch (err) {
      writeError = err;
    }
  })();

  const reader = stream.readable.getReader();
  const chunks: Uint8Array[] = [];
  let total = 0;
  try {
    while (true) {
      const { value, done } = await reader.read();
      if (done) break;
      total += value.byteLength;
      if (total > cap) {
        await reader.cancel();
        throw new Error(`Decompressed output exceeds limit ${cap}`);
      }
      chunks.push(value);
    }
  } finally {
    reader.releaseLock();
    await writePromise;
  }

  if (writeError) {
    throw writeError;
  }
  if (expectedLen !== undefined && total !== expectedLen) {
    throw new Error(`Decompressed size ${total} does not match expected ${expectedLen}`);
  }
  return concatBytes(chunks, total);
}

function savesEnough(originalLen: number, compressedLen: number): boolean {
  return compressedLen * 8 <= originalLen * 7;
}

export async function encryptObject(
  plaintext: Uint8Array,
  mode: EncryptionMode = 'chk-v1'
): Promise<{ ciphertext: Uint8Array; key: Uint8Array }> {
  if (mode === 'legacy-chk') return encryptChk(plaintext);
  if (mode === 'chk-v1') {
    const result = await encryptChk(plaintext);
    return { ciphertext: result.ciphertext, key: Uint8Array.of(1, ...result.key) };
  }
  if (mode === 'rnd-v1') {
    const rawKey = generateKey();
    return { ciphertext: await encrypt(plaintext, rawKey), key: Uint8Array.of(2, ...rawKey) };
  }
  if (mode === 'chk-deflate-v1') {
    const deflated = await deflateRaw(plaintext);
    const result = await encryptChk(deflated);
    return { ciphertext: result.ciphertext, key: Uint8Array.of(3, ...result.key) };
  }
  if (mode === 'rnd-deflate-v1') {
    const deflated = await deflateRaw(plaintext);
    const rawKey = generateKey();
    return { ciphertext: await encrypt(deflated, rawKey), key: Uint8Array.of(4, ...rawKey) };
  }
  throw new Error(`Unsupported encryption mode: ${mode}`);
}

/**
 * Encrypt a leaf data chunk, applying the leaf compression gate when `compress`
 * is enabled (or when `mode` is already a compressed suite). Tiny, oversized,
 * or poorly compressible chunks fall back to the corresponding uncompressed suite.
 */
export async function encryptLeafObject(
  plaintext: Uint8Array,
  mode: EncryptionMode = 'chk-v1',
  compress: boolean = false
): Promise<{ ciphertext: Uint8Array; key: Uint8Array }> {
  if (!compress && !isCompressedMode(mode)) {
    return encryptObject(plaintext, mode);
  }
  const base = uncompressedMode(mode);
  const target = compressedMode(base);
  if (
    !isCompressedMode(target)
    || plaintext.byteLength < COMPRESS_MIN_BYTES
    || plaintext.byteLength > MAX_COMPRESSED_CHUNK_OUTPUT
  ) {
    return encryptObject(plaintext, base);
  }
  if (plaintext.byteLength >= COMPRESS_PROBE_MIN_BYTES) {
    const probe = await deflateRaw(plaintext.subarray(0, COMPRESS_PROBE_BYTES));
    if (!savesEnough(COMPRESS_PROBE_BYTES, probe.byteLength)) {
      return encryptObject(plaintext, base);
    }
  }
  const deflated = await deflateRaw(plaintext);
  if (!savesEnough(plaintext.byteLength, deflated.byteLength)) {
    return encryptObject(plaintext, base);
  }
  if (target === 'chk-deflate-v1') {
    const result = await encryptChk(deflated);
    return { ciphertext: result.ciphertext, key: Uint8Array.of(3, ...result.key) };
  }
  const rawKey = generateKey();
  return { ciphertext: await encrypt(deflated, rawKey), key: Uint8Array.of(4, ...rawKey) };
}

export async function decryptObject(
  ciphertext: Uint8Array,
  key: Uint8Array,
  options?: DecryptOptions
): Promise<Uint8Array> {
  const mode = encryptionMode(key);
  if (mode === 'legacy-chk') return decryptChk(ciphertext, key);
  const rawKey = key.subarray(1);
  if (mode === 'chk-v1') return decryptChk(ciphertext, rawKey);
  if (mode === 'rnd-v1') return decrypt(ciphertext, rawKey);

  const expectedSize = options?.expectedSize;
  const maxSize = options?.maxSize ?? MAX_COMPRESSED_CHUNK_OUTPUT;
  const limit = expectedSize !== undefined ? Math.min(expectedSize, maxSize) : maxSize;
  if (expectedSize !== undefined && expectedSize > MAX_COMPRESSED_CHUNK_OUTPUT) {
    throw new Error(`Declared uncompressed size ${expectedSize} exceeds limit ${MAX_COMPRESSED_CHUNK_OUTPUT}`);
  }
  const deflated = mode === 'chk-deflate-v1'
    ? await decryptChk(ciphertext, rawKey)
    : await decrypt(ciphertext, rawKey);
  return inflateRawBounded(deflated, limit, expectedSize);
}
