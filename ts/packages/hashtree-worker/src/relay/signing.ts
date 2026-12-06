// @ts-nocheck
/**
 * Worker Signing & Encryption
 *
 * Provides signing, encryption, and gift wrap functions.
 * Uses nsec directly when available, delegates to main thread otherwise.
 */

import * as nip44 from 'nostr-tools/nip44';
import { finalizeEvent, type EventTemplate } from 'nostr-tools/pure';
import { getSecretKey, getEphemeralSecretKey } from './identity';
import type { SignedEvent, UnsignedEvent } from './protocol';

// Pending NIP-07 requests (waiting for main thread)
const pendingSignRequests = new Map<string, (event: SignedEvent | null, error?: string) => void>();
const pendingEncryptRequests = new Map<string, (ciphertext: string | null, error?: string) => void>();
const pendingDecryptRequests = new Map<string, (plaintext: string | null, error?: string) => void>();

// Response sender (set by worker.ts)
let postResponse: ((msg: unknown) => void) | null = null;

export function setResponseSender(fn: (msg: unknown) => void) {
  postResponse = fn;
}

function bytesToHex(bytes: Uint8Array): string {
  let hex = '';
  for (const byte of bytes) {
    hex += byte.toString(16).padStart(2, '0');
  }
  return hex;
}

function normalizeTagValue(value: unknown): string {
  if (typeof value === 'string') return value;
  if (typeof value === 'number' || typeof value === 'boolean' || typeof value === 'bigint') {
    return String(value);
  }
  if (value == null) return '';
  if (value instanceof Uint8Array) return bytesToHex(value);
  if (ArrayBuffer.isView(value)) {
    return bytesToHex(new Uint8Array(value.buffer, value.byteOffset, value.byteLength));
  }
  if (value instanceof ArrayBuffer) return bytesToHex(new Uint8Array(value));
  try {
    return JSON.stringify(value);
  } catch {
    return String(value);
  }
}

function sanitizeTags(tags: unknown): string[][] {
  if (!Array.isArray(tags)) return [];

  let needsSanitize = false;
  for (const tag of tags) {
    if (!Array.isArray(tag)) {
      needsSanitize = true;
      break;
    }
    for (const value of tag) {
      if (typeof value !== 'string') {
        needsSanitize = true;
        break;
      }
    }
    if (needsSanitize) break;
  }

  if (!needsSanitize) return tags as string[][];

  const sanitized: string[][] = [];
  for (const tag of tags) {
    if (!Array.isArray(tag)) continue;
    const normalized: string[] = [];
    for (const value of tag) {
      normalized.push(normalizeTagValue(value));
    }
    sanitized.push(normalized);
  }
  return sanitized;
}

// ============================================================================
// Signing
// ============================================================================

/**
 * Sign an event with user's real identity.
 * - For nsec login: signs directly with secret key
 * - For extension login: delegates to main thread via NIP-07
 */
export async function signEvent(template: EventTemplate): Promise<SignedEvent> {
  template.tags = sanitizeTags(template.tags ?? []);
  const secretKey = getSecretKey();
  if (secretKey) {
    const event = finalizeEvent(template, secretKey);
    return {
      id: event.id,
      pubkey: event.pubkey,
      kind: event.kind,
      content: event.content,
      tags: event.tags,
      created_at: event.created_at,
      sig: event.sig,
    };
  } else {
    return requestSign({
      kind: template.kind,
      created_at: template.created_at,
      content: template.content,
      tags: template.tags,
    });
  }
}

/**
 * Synchronous sign (only works with nsec, falls back to ephemeral)
 */
export function signEventSync(template: EventTemplate): SignedEvent {
  template.tags = sanitizeTags(template.tags ?? []);
  const secretKey = getSecretKey() || getEphemeralSecretKey();
  if (!secretKey) {
    throw new Error('No signing key available');
  }
  const event = finalizeEvent(template, secretKey);
  return {
    id: event.id,
    pubkey: event.pubkey,
    kind: event.kind,
    content: event.content,
    tags: event.tags,
    created_at: event.created_at,
    sig: event.sig,
  };
}

// ============================================================================
// Encryption
// ============================================================================

const MAX_CACHED_CONVERSATION_KEYS = 128;
let cachedSecretKeyRef: Uint8Array | null = null;
const conversationKeyCache = new Map<string, Uint8Array>();

export function clearConversationKeyCache(): void {
  for (const key of conversationKeyCache.values()) key.fill(0);
  conversationKeyCache.clear();
  cachedSecretKeyRef = null;
}

function getCachedConversationKey(secretKey: Uint8Array, peerPubkey: string): Uint8Array {
  if (cachedSecretKeyRef !== secretKey) {
    clearConversationKeyCache();
    cachedSecretKeyRef = secretKey;
  }
  const existing = conversationKeyCache.get(peerPubkey);
  if (existing) {
    conversationKeyCache.delete(peerPubkey);
    conversationKeyCache.set(peerPubkey, existing);
    return existing;
  }
  const derived = nip44.v2.utils.getConversationKey(secretKey, peerPubkey);
  if (conversationKeyCache.size >= MAX_CACHED_CONVERSATION_KEYS) {
    const oldest = conversationKeyCache.keys().next().value;
    if (oldest !== undefined) {
      conversationKeyCache.get(oldest)?.fill(0);
      conversationKeyCache.delete(oldest);
    }
  }
  conversationKeyCache.set(peerPubkey, derived);
  return derived;
}

/**
 * Encrypt plaintext for a recipient using NIP-44
 */
export async function encrypt(recipientPubkey: string, plaintext: string): Promise<string> {
  const secretKey = getSecretKey();
  if (secretKey) {
    const conversationKey = getCachedConversationKey(secretKey, recipientPubkey);
    return nip44.v2.encrypt(plaintext, conversationKey);
  } else {
    clearConversationKeyCache();
    return requestEncrypt(recipientPubkey, plaintext);
  }
}

/**
 * Decrypt ciphertext from a sender using NIP-44
 */
export async function decrypt(senderPubkey: string, ciphertext: string): Promise<string> {
  const secretKey = getSecretKey();
  if (secretKey) {
    const conversationKey = getCachedConversationKey(secretKey, senderPubkey);
    return nip44.v2.decrypt(ciphertext, conversationKey);
  } else {
    clearConversationKeyCache();
    return requestDecrypt(senderPubkey, ciphertext);
  }
}

// ============================================================================
// NIP-07 Delegation (for extension login)
// ============================================================================

async function requestSign(event: UnsignedEvent): Promise<SignedEvent> {
  const id = `sign_${Date.now()}_${Math.random().toString(36).slice(2)}`;

  return new Promise((resolve, reject) => {
    pendingSignRequests.set(id, (signed, error) => {
      if (error) reject(new Error(error));
      else if (signed) resolve(signed);
      else reject(new Error('Signing failed'));
    });

    postResponse?.({ type: 'signEvent', id, event });

    setTimeout(() => {
      if (pendingSignRequests.has(id)) {
        pendingSignRequests.delete(id);
        reject(new Error('Signing timeout'));
      }
    }, 60000);
  });
}

async function requestEncrypt(pubkey: string, plaintext: string): Promise<string> {
  const id = `enc_${Date.now()}_${Math.random().toString(36).slice(2)}`;

  return new Promise((resolve, reject) => {
    pendingEncryptRequests.set(id, (ciphertext, error) => {
      if (error) reject(new Error(error));
      else if (ciphertext) resolve(ciphertext);
      else reject(new Error('Encryption failed'));
    });

    postResponse?.({ type: 'nip44Encrypt', id, pubkey, plaintext });

    setTimeout(() => {
      if (pendingEncryptRequests.has(id)) {
        pendingEncryptRequests.delete(id);
        reject(new Error('Encryption timeout'));
      }
    }, 30000);
  });
}

async function requestDecrypt(pubkey: string, ciphertext: string): Promise<string> {
  const id = `dec_${Date.now()}_${Math.random().toString(36).slice(2)}`;

  return new Promise((resolve, reject) => {
    pendingDecryptRequests.set(id, (plaintext, error) => {
      if (error) reject(new Error(error));
      else if (plaintext) resolve(plaintext);
      else reject(new Error('Decryption failed'));
    });

    postResponse?.({ type: 'nip44Decrypt', id, pubkey, ciphertext });

    setTimeout(() => {
      if (pendingDecryptRequests.has(id)) {
        pendingDecryptRequests.delete(id);
        reject(new Error('Decryption timeout'));
      }
    }, 30000);
  });
}

// ============================================================================
// Response Handlers (called by worker.ts when main thread responds)
// ============================================================================

export function handleSignedResponse(id: string, event?: SignedEvent, error?: string) {
  const resolver = pendingSignRequests.get(id);
  if (resolver) {
    pendingSignRequests.delete(id);
    resolver(event || null, error);
  }
}

export function handleEncryptedResponse(id: string, ciphertext?: string, error?: string) {
  const resolver = pendingEncryptRequests.get(id);
  if (resolver) {
    pendingEncryptRequests.delete(id);
    resolver(ciphertext || null, error);
  }
}

export function handleDecryptedResponse(id: string, plaintext?: string, error?: string) {
  const resolver = pendingDecryptRequests.get(id);
  if (resolver) {
    pendingDecryptRequests.delete(id);
    resolver(plaintext || null, error);
  }
}
