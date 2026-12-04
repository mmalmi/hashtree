import { encode } from '@msgpack/msgpack';
import type { StoredNostrEvent } from './events.js';
import {
  validateCreatedAt,
  validateEventShape,
  validateHex128,
  validateHex64,
  validateKind,
} from './eventValidation.js';

export const NOSTR_EVENT_ENVELOPE_VERSION = 1;

const MAX_ARRAY_LENGTH = 100_000;
const MAX_STR_LENGTH = 16 * 1024 * 1024;
const MAX_SAFE_UINT64_HI = 0x1fffff;

const eventTextDecoder = new TextDecoder('utf-8', { ignoreBOM: true, fatal: true });

interface Cursor {
  offset: number;
}

function readArrayLength(data: Uint8Array, cursor: Cursor): number {
  if (cursor.offset >= data.length) {
    throw new Error('Unexpected end of Nostr event envelope');
  }
  const b = data[cursor.offset]!;
  if ((b & 0xf0) === 0x90) {
    cursor.offset += 1;
    return b & 0x0f;
  }
  if (b === 0xdc) {
    if (cursor.offset + 3 > data.length) {
      throw new Error('Unexpected end of Nostr event envelope');
    }
    const len = (data[cursor.offset + 1]! << 8) | data[cursor.offset + 2]!;
    cursor.offset += 3;
    return len;
  }
  if (b === 0xdd) {
    if (cursor.offset + 5 > data.length) {
      throw new Error('Unexpected end of Nostr event envelope');
    }
    const len =
      ((data[cursor.offset + 1]! << 24) >>> 0) +
      (data[cursor.offset + 2]! << 16) +
      (data[cursor.offset + 3]! << 8) +
      data[cursor.offset + 4]!;
    cursor.offset += 5;
    return len;
  }
  return -1;
}

function readNonNegativeSafeInt(data: Uint8Array, cursor: Cursor): number | null {
  if (cursor.offset >= data.length) {
    throw new Error('Unexpected end of Nostr event envelope');
  }
  const b = data[cursor.offset]!;
  if (b <= 0x7f) {
    cursor.offset += 1;
    return b;
  }
  if (b === 0xcc) {
    if (cursor.offset + 2 > data.length) {
      throw new Error('Unexpected end of Nostr event envelope');
    }
    const value = data[cursor.offset + 1]!;
    cursor.offset += 2;
    return value;
  }
  if (b === 0xcd) {
    if (cursor.offset + 3 > data.length) {
      throw new Error('Unexpected end of Nostr event envelope');
    }
    const value = (data[cursor.offset + 1]! << 8) | data[cursor.offset + 2]!;
    cursor.offset += 3;
    return value;
  }
  if (b === 0xce) {
    if (cursor.offset + 5 > data.length) {
      throw new Error('Unexpected end of Nostr event envelope');
    }
    const value =
      ((data[cursor.offset + 1]! << 24) >>> 0) +
      (data[cursor.offset + 2]! << 16) +
      (data[cursor.offset + 3]! << 8) +
      data[cursor.offset + 4]!;
    cursor.offset += 5;
    return value;
  }
  if (b === 0xcf) {
    if (cursor.offset + 9 > data.length) {
      throw new Error('Unexpected end of Nostr event envelope');
    }
    const hi =
      ((data[cursor.offset + 1]! << 24) >>> 0) +
      (data[cursor.offset + 2]! << 16) +
      (data[cursor.offset + 3]! << 8) +
      data[cursor.offset + 4]!;
    const lo =
      ((data[cursor.offset + 5]! << 24) >>> 0) +
      (data[cursor.offset + 6]! << 16) +
      (data[cursor.offset + 7]! << 8) +
      data[cursor.offset + 8]!;
    cursor.offset += 9;
    if (hi > MAX_SAFE_UINT64_HI) {
      return null;
    }
    return hi * 4_294_967_296 + lo;
  }
  if (b === 0xd0) {
    if (cursor.offset + 2 > data.length) {
      throw new Error('Unexpected end of Nostr event envelope');
    }
    const raw = data[cursor.offset + 1]!;
    cursor.offset += 2;
    return raw < 0x80 ? raw : null;
  }
  if (b === 0xd1) {
    if (cursor.offset + 3 > data.length) {
      throw new Error('Unexpected end of Nostr event envelope');
    }
    const raw = (data[cursor.offset + 1]! << 8) | data[cursor.offset + 2]!;
    cursor.offset += 3;
    return raw < 0x8000 ? raw : null;
  }
  if (b === 0xd2) {
    if (cursor.offset + 5 > data.length) {
      throw new Error('Unexpected end of Nostr event envelope');
    }
    const raw =
      ((data[cursor.offset + 1]! << 24) >>> 0) +
      (data[cursor.offset + 2]! << 16) +
      (data[cursor.offset + 3]! << 8) +
      data[cursor.offset + 4]!;
    cursor.offset += 5;
    return raw < 0x8000_0000 ? raw : null;
  }
  if (b === 0xd3) {
    if (cursor.offset + 9 > data.length) {
      throw new Error('Unexpected end of Nostr event envelope');
    }
    const hi =
      ((data[cursor.offset + 1]! << 24) >>> 0) +
      (data[cursor.offset + 2]! << 16) +
      (data[cursor.offset + 3]! << 8) +
      data[cursor.offset + 4]!;
    const lo =
      ((data[cursor.offset + 5]! << 24) >>> 0) +
      (data[cursor.offset + 6]! << 16) +
      (data[cursor.offset + 7]! << 8) +
      data[cursor.offset + 8]!;
    cursor.offset += 9;
    if (hi > MAX_SAFE_UINT64_HI) {
      return null;
    }
    return hi * 4_294_967_296 + lo;
  }
  if (b === 0xcb) {
    if (cursor.offset + 9 > data.length) {
      throw new Error('Unexpected end of Nostr event envelope');
    }
    const view = new DataView(data.buffer, data.byteOffset + cursor.offset + 1, 8);
    const value = view.getFloat64(0, false);
    cursor.offset += 9;
    return Number.isInteger(value) && value >= 0 && Number.isSafeInteger(value) ? value : null;
  }
  return null;
}

function readStrictUtf8String(data: Uint8Array, cursor: Cursor, typeErrorMessage: string): string {
  if (cursor.offset >= data.length) {
    throw new Error('Unexpected end of Nostr event envelope');
  }
  const b = data[cursor.offset]!;
  let len: number;
  if ((b & 0xe0) === 0xa0) {
    len = b & 0x1f;
    cursor.offset += 1;
  } else if (b === 0xd9) {
    if (cursor.offset + 2 > data.length) {
      throw new Error('Unexpected end of Nostr event envelope');
    }
    len = data[cursor.offset + 1]!;
    cursor.offset += 2;
  } else if (b === 0xda) {
    if (cursor.offset + 3 > data.length) {
      throw new Error('Unexpected end of Nostr event envelope');
    }
    len = (data[cursor.offset + 1]! << 8) | data[cursor.offset + 2]!;
    cursor.offset += 3;
  } else if (b === 0xdb) {
    if (cursor.offset + 5 > data.length) {
      throw new Error('Unexpected end of Nostr event envelope');
    }
    len =
      ((data[cursor.offset + 1]! << 24) >>> 0) +
      (data[cursor.offset + 2]! << 16) +
      (data[cursor.offset + 3]! << 8) +
      data[cursor.offset + 4]!;
    cursor.offset += 5;
  } else {
    throw new Error(typeErrorMessage);
  }

  if (len > MAX_STR_LENGTH) {
    throw new Error('Nostr event envelope string exceeds maximum length');
  }
  const start = cursor.offset;
  const end = start + len;
  if (end > data.length) {
    throw new Error('Unexpected end of Nostr event envelope');
  }
  cursor.offset = end;

  if (len === 0) {
    return '';
  }
  if (len === 1) {
    const byte = data[start]!;
    if (byte < 0x80) {
      return String.fromCharCode(byte);
    }
  }
  return eventTextDecoder.decode(data.subarray(start, end));
}

export function encodeStoredNostrEventMsgpack(event: StoredNostrEvent): Uint8Array {
  const normalized = validateEventShape(event);
  return encode([
    NOSTR_EVENT_ENVELOPE_VERSION,
    normalized.id,
    normalized.pubkey,
    normalized.created_at,
    normalized.kind,
    normalized.tags,
    normalized.content,
    normalized.sig,
  ]);
}

/**
 * Single-pass MessagePack decoder for the fixed 8-element Nostr event envelope.
 * Enforces MessagePack `str` wire types (rejecting `bin`), rejects malformed
 * UTF-8 (`fatal: true`), and preserves leading U+FEFF (`ignoreBOM: true`) so
 * decoded strings remain byte-faithful to signed Nostr payloads.
 */
export function decodeStoredNostrEventMsgpack(data: Uint8Array): StoredNostrEvent {
  const cursor: Cursor = { offset: 0 };
  const envelopeLen = readArrayLength(data, cursor);
  if (envelopeLen !== 8) {
    throw new Error('Invalid Nostr event envelope');
  }

  const version = readNonNegativeSafeInt(data, cursor);
  if (version !== NOSTR_EVENT_ENVELOPE_VERSION) {
    throw new Error(`Unsupported Nostr event envelope version: ${String(version)}`);
  }

  const id = readStrictUtf8String(data, cursor, 'Invalid Nostr event envelope fields');
  const pubkey = readStrictUtf8String(data, cursor, 'Invalid Nostr event envelope fields');

  const createdAt = readNonNegativeSafeInt(data, cursor);
  if (createdAt === null) {
    throw new Error('Invalid Nostr event created_at');
  }

  const kind = readNonNegativeSafeInt(data, cursor);
  if (kind === null) {
    throw new Error('Invalid Nostr event kind');
  }

  const tagCount = readArrayLength(data, cursor);
  if (tagCount < 0) {
    throw new Error('Nostr event tags must be an array');
  }
  if (tagCount > MAX_ARRAY_LENGTH) {
    throw new Error('Nostr event tags exceed maximum array length');
  }
  const tags: string[][] = new Array(tagCount);
  for (let i = 0; i < tagCount; i += 1) {
    const memberCount = readArrayLength(data, cursor);
    if (memberCount < 0) {
      throw new Error('Nostr event tags must be an array of string arrays');
    }
    if (memberCount > MAX_ARRAY_LENGTH) {
      throw new Error('Nostr event tag exceeds maximum array length');
    }
    const tag: string[] = new Array(memberCount);
    for (let j = 0; j < memberCount; j += 1) {
      tag[j] = readStrictUtf8String(data, cursor, 'Nostr event tags must be an array of string arrays');
    }
    tags[i] = tag;
  }

  const content = readStrictUtf8String(data, cursor, 'Invalid Nostr event envelope fields');
  const sig = readStrictUtf8String(data, cursor, 'Invalid Nostr event envelope fields');

  if (cursor.offset !== data.length) {
    throw new Error('Invalid Nostr event envelope');
  }

  return {
    id: validateHex64(id, 'event id'),
    pubkey: validateHex64(pubkey, 'pubkey'),
    created_at: validateCreatedAt(createdAt),
    kind: validateKind(kind),
    tags,
    content,
    sig: validateHex128(sig, 'signature'),
  };
}
