/**
 * NostrRefResolver - Maps npub/treename keys to merkle root hashes (refs)
 *
 * Key format: "npub1.../treename"
 *
 * This resolver provides direct callback subscriptions that bypass React's
 * render cycle. Components can subscribe to hash changes and update directly
 * (e.g., MediaSource append) without triggering re-renders.
 */
import type {
  RefResolver,
  CID,
  RefResolverListEntry,
  SubscribeVisibilityInfo,
  PublishOptions,
  PublishResult,
  RefResolverSubscriptionMetadata,
} from '@hashtree/core';
import { fromHex, toHex, cid, objectKeyFromHex } from '@hashtree/core';
import {
  encryptKeyForLink,
  computeKeyId,
  generateLinkKey,
  type TreeVisibility,
} from '@hashtree/core';
import { verifyEvent } from 'nostr-tools/pure';
import {
  HASHTREE_LABEL,
  HASHTREE_ROOT_KIND,
  HASHTREE_ROOT_KINDS,
  isHashtreeRootKind,
} from '../snapshot.js';

const MAX_NPUB_DECODE_CACHE = 1_024;
const MAX_LOCAL_LIST_CACHE_NPUBS = 256;
const MAX_LOCAL_LIST_CACHE_ENTRIES_PER_NPUB = 1_000;
const HEX_64_RE = /^[0-9a-fA-F]{64}$/;

// Nostr event structure (minimal)
export interface NostrEvent {
  id?: string;
  pubkey: string;
  kind: number;
  content: string;
  tags: string[][];
  created_at: number;
  sig?: string;
}

function verifyRootEventSignature(event: NostrEvent): boolean {
  if (typeof event.sig === 'string') {
    if (typeof event.id !== 'string') {
      return false;
    }
    try {
      return verifyEvent({
        id: event.id,
        pubkey: event.pubkey,
        created_at: event.created_at,
        kind: event.kind,
        tags: event.tags,
        content: event.content,
        sig: event.sig,
      });
    } catch {
      return false;
    }
  }
  return true;
}

// Type definitions for nip19
export interface Nip19Like {
  decode(str: string): { type: string; data: unknown };
  npubEncode(pubkey: string): string;
}

// Filter for querying events
export interface NostrFilter {
  kinds?: number[];
  authors?: string[];
  '#d'?: string[];
  '#l'?: string[];
}

// Subscription entry
interface SubscriptionEntry {
  unsubscribe: () => void;
  callbacks: Set<(
    cid: CID | null,
    visibilityInfo?: SubscribeVisibilityInfo,
    metadata?: RefResolverSubscriptionMetadata
  ) => void>;
  currentHash: string | null;
  currentKey: string | null;
  currentCid: CID | null;
  currentVisibility: SubscribeVisibilityInfo | null;
  latestCreatedAt: number;
  latestEventId: string | null;
}

type CachedListEntry = ParsedTreeVisibility & {
  created_at: number;
  eventId?: string;
  parsedCid?: CID;
};

/**
 * Parsed visibility info from a nostr event
 */
export interface ParsedTreeVisibility {
  hash: string;
  visibility: TreeVisibility;
  /** All l-tags attached to the tree event */
  labels?: string[];
  /** Plaintext key (for public trees) */
  key?: string;
  /** Encrypted key (for link-visible trees) - decrypt with link key */
  encryptedKey?: string;
  /** Key ID (for link-visible trees) - identifies which link key to use */
  keyId?: string;
  /** Self-encrypted key (for private/link-visible trees) - decrypt with NIP-44 */
  selfEncryptedKey?: string;
  /** Self-encrypted link key (for link-visible trees) - allows owner to recover link key for sharing */
  selfEncryptedLinkKey?: string;
}

interface LegacyContentPayload {
  hash?: string;
  key?: string;
  visibility?: TreeVisibility;
  encryptedKey?: string;
  keyId?: string;
  selfEncryptedKey?: string;
  selfEncryptedLinkKey?: string;
}

interface ExtractedEventTags {
  dTag?: string;
  hashTag?: string;
  keyTag?: string;
  encryptedKeyTag?: string;
  keyIdTag?: string;
  selfEncryptedKeyTag?: string;
  selfEncryptedLinkKeyTag?: string;
  hasAnyLabel: boolean;
  hasHashtreeLabel: boolean;
  labels: string[];
}

function extractEventTags(event: NostrEvent): ExtractedEventTags {
  let dTag: string | undefined;
  let hashTag: string | undefined;
  let keyTag: string | undefined;
  let encryptedKeyTag: string | undefined;
  let keyIdTag: string | undefined;
  let selfEncryptedKeyTag: string | undefined;
  let selfEncryptedLinkKeyTag: string | undefined;
  let hasAnyLabel = false;
  let hasHashtreeLabel = false;
  let firstLabel: string | undefined;
  let labels: string[] | undefined;
  let labelSet: Set<string> | undefined;

  const tags = event.tags;
  for (let i = 0; i < tags.length; i += 1) {
    const tag = tags[i];
    if (!tag || tag.length === 0) continue;
    const name = tag[0];
    const value = tag[1];
    switch (name) {
      case 'd':
        if (dTag === undefined) dTag = value;
        break;
      case 'l':
        hasAnyLabel = true;
        if (value === HASHTREE_LABEL) {
          hasHashtreeLabel = true;
        }
        if (typeof value === 'string' && value.length > 0) {
          if (firstLabel === undefined) {
            firstLabel = value;
          } else if (!labels) {
            if (value !== firstLabel) {
              labels = [firstLabel, value];
              labelSet = new Set(labels);
            }
          } else if (!labelSet!.has(value)) {
            labelSet!.add(value);
            labels.push(value);
          }
        }
        break;
      case 'hash':
        if (hashTag === undefined) hashTag = value;
        break;
      case 'key':
        if (keyTag === undefined) keyTag = value;
        break;
      case 'encryptedKey':
        if (encryptedKeyTag === undefined) encryptedKeyTag = value;
        break;
      case 'keyId':
        if (keyIdTag === undefined) keyIdTag = value;
        break;
      case 'selfEncryptedKey':
        if (selfEncryptedKeyTag === undefined) selfEncryptedKeyTag = value;
        break;
      case 'selfEncryptedLinkKey':
        if (selfEncryptedLinkKeyTag === undefined) selfEncryptedLinkKeyTag = value;
        break;
      default:
        break;
    }
  }

  return {
    dTag,
    hashTag,
    keyTag,
    encryptedKeyTag,
    keyIdTag,
    selfEncryptedKeyTag,
    selfEncryptedLinkKeyTag,
    hasAnyLabel,
    hasHashtreeLabel,
    labels: labels ?? (firstLabel !== undefined ? [firstLabel] : []),
  };
}

function uniqueLabels(labels: string[]): string[] {
  const seen = new Set<string>();
  const result: string[] = [];
  for (const label of labels) {
    if (!label || seen.has(label)) continue;
    seen.add(label);
    result.push(label);
  }
  return result;
}

function compareReplaceableEventOrder(
  candidateCreatedAt: number,
  candidateEventId: string | null | undefined,
  currentCreatedAt: number,
  currentEventId: string | null | undefined,
): number {
  if (candidateCreatedAt !== currentCreatedAt) {
    return candidateCreatedAt - currentCreatedAt;
  }

  const candidateId = candidateEventId ?? '';
  const currentId = currentEventId ?? '';
  if (candidateId === currentId) {
    return 0;
  }

  if (!candidateId) return -1;
  if (!currentId) return 1;
  return currentId.localeCompare(candidateId);
}

function visibilityEquals(
  current: SubscribeVisibilityInfo | null,
  next: ParsedTreeVisibility,
): boolean {
  if (!current) return false;
  return current.visibility === next.visibility
    && current.encryptedKey === next.encryptedKey
    && current.keyId === next.keyId
    && current.selfEncryptedKey === next.selfEncryptedKey
    && current.selfEncryptedLinkKey === next.selfEncryptedLinkKey;
}

function buildCachedCid(hashHex: string, keyHex?: string): CID | undefined {
  if (!hashHex) return undefined;
  try {
    return cid(fromHex(hashHex), keyHex ? objectKeyFromHex(keyHex) : undefined);
  } catch {
    return undefined;
  }
}

function parseLegacyContent(event: NostrEvent): LegacyContentPayload | null {
  const content = event.content?.trim();
  if (!content) return null;

  if (content.charCodeAt(0) === 123 /* '{' */) {
    try {
      const parsed = JSON.parse(content);
      if (parsed && typeof parsed === 'object') {
        const payload = parsed as Record<string, unknown>;
        return {
          hash: typeof payload.hash === 'string' ? payload.hash : undefined,
          key: typeof payload.key === 'string' ? payload.key : undefined,
          visibility: typeof payload.visibility === 'string' ? payload.visibility as TreeVisibility : undefined,
          encryptedKey: typeof payload.encryptedKey === 'string' ? payload.encryptedKey : undefined,
          keyId: typeof payload.keyId === 'string' ? payload.keyId : undefined,
          selfEncryptedKey: typeof payload.selfEncryptedKey === 'string' ? payload.selfEncryptedKey : undefined,
          selfEncryptedLinkKey: typeof payload.selfEncryptedLinkKey === 'string' ? payload.selfEncryptedLinkKey : undefined,
        };
      }
    } catch {
      // Ignore JSON parse errors.
    }
  }

  if (HEX_64_RE.test(content)) {
    return { hash: content };
  }

  return null;
}

/**
 * Parse hash and visibility info from pre-extracted nostr event tags.
 * Supports all visibility levels: public, link-visible, private.
 */
function parseHashAndVisibilityFromTags(
  event: NostrEvent,
  tags: ExtractedEventTags,
): (ParsedTreeVisibility & { parsedCid: CID }) | null {
  const legacyContent = tags.hashTag ? null : parseLegacyContent(event);
  const hash = tags.hashTag ?? legacyContent?.hash;
  if (!hash) return null;

  const key = tags.keyTag ?? legacyContent?.key;
  let parsedCid: CID;
  try {
    const keyBytes = key !== undefined ? objectKeyFromHex(key) : undefined;
    parsedCid = cid(fromHex(hash), keyBytes);
  } catch {
    return null;
  }

  const encryptedKey = tags.encryptedKeyTag ?? legacyContent?.encryptedKey;
  const keyId = tags.keyIdTag ?? legacyContent?.keyId;
  const selfEncryptedKey = tags.selfEncryptedKeyTag ?? legacyContent?.selfEncryptedKey;
  const selfEncryptedLinkKey = tags.selfEncryptedLinkKeyTag ?? legacyContent?.selfEncryptedLinkKey;
  const labels = tags.labels;

  let visibility: TreeVisibility;
  if (encryptedKey) {
    // encryptedKey means link-visible (shareable via link)
    // May also have selfEncryptedKey for owner access
    visibility = 'link-visible';
  } else if (selfEncryptedKey) {
    // Only selfEncryptedKey (no encryptedKey) means private
    visibility = 'private';
  } else {
    visibility = legacyContent?.visibility ?? 'public';
  }

  return {
    hash,
    visibility,
    labels,
    key,
    encryptedKey,
    keyId,
    selfEncryptedKey,
    selfEncryptedLinkKey,
    parsedCid,
  };
}

function buildListResult(
  npubStr: string,
  entriesByDTag: Map<string, CachedListEntry>,
): RefResolverListEntry[] {
  const result: RefResolverListEntry[] = [];
  for (const [dTag, entry] of entriesByDTag) {
    if (!entry.hash) continue; // Skip deleted trees
    const entryCid = entry.parsedCid ?? buildCachedCid(entry.hash, entry.key);
    if (!entryCid) continue;
    entry.parsedCid = entryCid;
    result.push({
      key: `${npubStr}/${dTag}`,
      cid: entryCid,
      labels: entry.labels,
      visibility: entry.visibility,
      encryptedKey: entry.encryptedKey,
      keyId: entry.keyId,
      selfEncryptedKey: entry.selfEncryptedKey,
      selfEncryptedLinkKey: entry.selfEncryptedLinkKey,
      createdAt: entry.created_at,
    });
  }
  return result;
}

/** Event type for publishing (created_at optional - usually auto-set by NDK) */
export type NostrPublishEvent = Omit<NostrEvent, 'id' | 'pubkey' | 'created_at'> & { created_at?: number };

/**
 * Visibility callbacks for encryption/decryption
 * Used for private trees (NIP-44 self-encryption)
 */
export interface VisibilityCallbacks {
  /** NIP-44 encrypt data to a pubkey */
  encrypt?: (data: Uint8Array, toPubkey: string) => Promise<string>;
  /** NIP-44 decrypt data from a pubkey */
  decrypt?: (ciphertext: string, fromPubkey: string) => Promise<Uint8Array | null>;
  /** Get link key from URL context (for link-visible trees) */
  getLinkKey?: () => Uint8Array | null;
}

export interface NostrRefResolverConfig {
  /** Subscribe to nostr events - returns unsubscribe function */
  subscribe: (filter: NostrFilter, onEvent: (event: NostrEvent) => void) => () => void;
  /** Publish a nostr event - returns true on success. created_at is optional (for delete events) */
  publish: (event: NostrPublishEvent) => Promise<boolean>;
  /** Get current user's pubkey (for ownership checks) */
  getPubkey: () => string | null;
  /** nip19 encode/decode functions from nostr-tools */
  nip19: Nip19Like;
  /** Optional visibility callbacks for private/link-visible trees */
  visibility?: VisibilityCallbacks;
}

/**
 * Create a NostrRefResolver instance
 */
export function createNostrRefResolver(config: NostrRefResolverConfig): RefResolver {
  const { subscribe: nostrSubscribe, publish: nostrPublish, getPubkey, nip19, visibility } = config;

  // Active subscriptions by key
  const subscriptions = new Map<string, SubscriptionEntry>();

  // Active list subscriptions by npub prefix
  // Supports multiple callbacks per npub (multiple components can subscribe)
  interface ListSubscriptionEntry {
    npub: string;
    entriesByDTag: Map<string, CachedListEntry>;
    callbacks: Set<(entries: RefResolverListEntry[]) => void>;
    emitNow: () => void;
    stop: () => void;
  }
  const listSubscriptions = new Map<string, ListSubscriptionEntry>();

  // Bounded LRU cache for nip19.decode(npub)
  const npubDecodeCache = new Map<string, string | null>();

  // Bounded persistent local cache for list entries (survives subscription lifecycle)
  // Key is npub, value is map of tree name -> entry
  const localListCache = new Map<string, Map<string, CachedListEntry>>();

  function decodeNpub(npubStr: string): string | null {
    const cached = npubDecodeCache.get(npubStr);
    if (cached !== undefined) {
      npubDecodeCache.delete(npubStr);
      npubDecodeCache.set(npubStr, cached);
      return cached;
    }
    let pubkey: string | null = null;
    try {
      const decoded = nip19.decode(npubStr);
      if (decoded.type === 'npub' && typeof decoded.data === 'string') {
        pubkey = decoded.data;
      }
    } catch {
      pubkey = null;
    }
    if (npubDecodeCache.size >= MAX_NPUB_DECODE_CACHE) {
      const oldest = npubDecodeCache.keys().next().value;
      if (oldest !== undefined) {
        npubDecodeCache.delete(oldest);
      }
    }
    npubDecodeCache.set(npubStr, pubkey);
    return pubkey;
  }

  function setLocalListCacheEntry(npubStr: string, treeName: string, entry: CachedListEntry): void {
    let npubCache = localListCache.get(npubStr);
    if (npubCache) {
      localListCache.delete(npubStr);
      localListCache.set(npubStr, npubCache);
    } else {
      if (localListCache.size >= MAX_LOCAL_LIST_CACHE_NPUBS) {
        const oldestNpub = localListCache.keys().next().value;
        if (oldestNpub !== undefined) {
          localListCache.delete(oldestNpub);
        }
      }
      npubCache = new Map();
      localListCache.set(npubStr, npubCache);
    }
    npubCache.delete(treeName);
    if (npubCache.size >= MAX_LOCAL_LIST_CACHE_ENTRIES_PER_NPUB) {
      const oldestTree = npubCache.keys().next().value;
      if (oldestTree !== undefined) {
        npubCache.delete(oldestTree);
      }
    }
    npubCache.set(treeName, entry);
  }

  function nextReplaceableCreatedAt(key: string, npubStr: string, treeName: string, minimum: number): number {
    let latestKnown = 0;

    const activeSub = subscriptions.get(key);
    if (activeSub?.latestCreatedAt) {
      latestKnown = Math.max(latestKnown, activeSub.latestCreatedAt);
    }

    const cachedEntry = localListCache.get(npubStr)?.get(treeName);
    if (cachedEntry?.created_at) {
      latestKnown = Math.max(latestKnown, cachedEntry.created_at);
    }

    const activeListEntry = listSubscriptions.get(npubStr)?.entriesByDTag.get(treeName);
    if (activeListEntry?.created_at) {
      latestKnown = Math.max(latestKnown, activeListEntry.created_at);
    }

    return latestKnown >= minimum ? latestKnown + 1 : minimum;
  }

  /**
   * Parse a pointer key into pubkey and tree name
   * Key format: "npub1.../treename" or "npub1.../path/to/treename"
   */
  function parseKey(key: string): { npubStr: string; pubkey: string; treeName: string } | null {
    const slashIdx = key.indexOf('/');
    if (slashIdx === -1) return null;

    const npubStr = key.slice(0, slashIdx);
    const treeName = key.slice(slashIdx + 1);
    if (!treeName) return null;

    const pubkey = decodeNpub(npubStr);
    if (!pubkey) return null;
    return { npubStr, pubkey, treeName };
  }

  return {
    /**
     * Resolve a key to its current CID.
     * Waits indefinitely until found - caller should apply timeout if needed.
     */
    async resolve(key: string): Promise<CID | null> {
      const parsed = parseKey(key);
      if (!parsed) return null;

      const { pubkey, treeName } = parsed;

      return new Promise((resolve) => {
        let latestCid: CID | null = null;
        let latestCreatedAt = 0;
        let latestEventId: string | null = null;
        let resolveTimeout: ReturnType<typeof setTimeout> | null = null;

        const doResolve = () => {
          unsubscribe();
          resolve(latestCid);
        };

        const unsubscribe = nostrSubscribe(
          {
            kinds: [...HASHTREE_ROOT_KINDS],
            authors: [pubkey],
            '#d': [treeName],
          },
          (event) => {
            if (event.pubkey !== pubkey || !isHashtreeRootKind(event.kind)) return;
            if (event.id && event.id === latestEventId) return;

            const tags = extractEventTags(event);
            if (tags.dTag !== treeName) return;
            if (tags.hasAnyLabel && !tags.hasHashtreeLabel) return;

            const eventCreatedAt = event.created_at || 0;
            const order = compareReplaceableEventOrder(
              eventCreatedAt,
              event.id ?? null,
              latestCreatedAt,
              latestEventId,
            );
            if (latestCid !== null && order <= 0) return;

            const parsedEvent = parseHashAndVisibilityFromTags(event, tags);
            if (!parsedEvent) return;

            if (!verifyRootEventSignature(event)) return;

            if (order > 0 || latestCid === null) {
              latestCreatedAt = eventCreatedAt;
              latestEventId = event.id ?? null;
              latestCid = parsedEvent.parsedCid;
            }

            // Debounce: wait 100ms after last event to allow newer events to arrive
            // This handles the case where relay sends multiple events for replaceable events
            if (resolveTimeout) {
              clearTimeout(resolveTimeout);
            }
            resolveTimeout = setTimeout(doResolve, 100);
          }
        );
      });
    },

    /**
     * Subscribe to CID changes for a key.
     * Callback fires on each update (including initial value).
     * This runs outside React render cycle.
     */
    subscribe(
      key: string,
      callback: (
        cid: CID | null,
        visibilityInfo?: SubscribeVisibilityInfo,
        metadata?: RefResolverSubscriptionMetadata
      ) => void
    ): () => void {
      const parsed = parseKey(key);
      if (!parsed) {
        callback(null);
        return () => {};
      }

      const { npubStr, pubkey, treeName } = parsed;

      // Check if we already have a subscription for this key
      let sub = subscriptions.get(key);

      if (sub) {
        // Add callback to existing subscription
        sub.callbacks.add(callback);
        // Fire immediately with current value
        if (sub.currentCid) {
          callback(
            sub.currentCid,
            sub.currentVisibility ?? undefined,
            {
              updatedAt: sub.latestCreatedAt,
              eventId: sub.latestEventId ?? undefined,
            }
          );
        }
      } else {
        // Helper to notify all callbacks
        const notifyCallbacks = (subEntry: SubscriptionEntry) => {
          if (!subEntry.currentCid) return;
          const visibilityInfo = subEntry.currentVisibility ?? undefined;
          const metadata = {
            updatedAt: subEntry.latestCreatedAt,
            eventId: subEntry.latestEventId ?? undefined,
          };
          for (const cb of subEntry.callbacks) {
            try {
              cb(subEntry.currentCid, visibilityInfo, metadata);
            } catch (e) {
              console.error('Resolver callback error:', e);
            }
          }
        };

        // Create new subscription for live updates
        const unsubscribe = nostrSubscribe(
          {
            kinds: [...HASHTREE_ROOT_KINDS],
            authors: [pubkey],
            '#d': [treeName],
          },
          (event) => {
            if (event.pubkey !== pubkey || !isHashtreeRootKind(event.kind)) return;

            const subEntry = subscriptions.get(key);
            if (!subEntry) return;
            if (event.id && event.id === subEntry.latestEventId) return;

            const tags = extractEventTags(event);
            if (tags.dTag !== treeName) return;
            if (tags.hasAnyLabel && !tags.hasHashtreeLabel) return;

            const eventCreatedAt = event.created_at || 0;
            const eventOrder = compareReplaceableEventOrder(
              eventCreatedAt,
              event.id ?? null,
              subEntry.latestCreatedAt,
              subEntry.latestEventId,
            );
            if (eventOrder < 0) return;

            const visibilityData = parseHashAndVisibilityFromTags(event, tags);
            if (!visibilityData) return;

            const newHash = visibilityData.hash;
            const newKey = visibilityData.key;
            const hasChangedData =
              newHash !== subEntry.currentHash ||
              (newKey ?? null) !== subEntry.currentKey ||
              !visibilityEquals(subEntry.currentVisibility, visibilityData);

            if (eventOrder === 0 && !hasChangedData) return;

            if (!verifyRootEventSignature(event)) return;

            subEntry.currentHash = newHash;
            subEntry.currentKey = newKey || null;
            subEntry.currentCid = visibilityData.parsedCid;
            subEntry.latestCreatedAt = eventCreatedAt;
            subEntry.latestEventId = event.id ?? null;

            // Build visibility info for callback
            const visibilityInfo: SubscribeVisibilityInfo = {
              visibility: visibilityData.visibility,
              encryptedKey: visibilityData.encryptedKey,
              keyId: visibilityData.keyId,
              selfEncryptedKey: visibilityData.selfEncryptedKey,
              selfEncryptedLinkKey: visibilityData.selfEncryptedLinkKey,
            };
            subEntry.currentVisibility = visibilityInfo;

            // Update localListCache so other subscriptions can find this data
            setLocalListCacheEntry(npubStr, treeName, {
              hash: newHash,
              visibility: visibilityData.visibility,
              labels: visibilityData.labels,
              key: newKey,
              encryptedKey: visibilityData.encryptedKey,
              keyId: visibilityData.keyId,
              selfEncryptedKey: visibilityData.selfEncryptedKey,
              selfEncryptedLinkKey: visibilityData.selfEncryptedLinkKey,
              created_at: eventCreatedAt,
              eventId: event.id,
              parsedCid: visibilityData.parsedCid,
            });

            notifyCallbacks(subEntry);
          }
        );

        // Check localListCache for initial values (from recent publish calls)
        const cachedEntry = localListCache.get(npubStr)?.get(treeName);
        const cachedCid = cachedEntry?.hash
          ? (cachedEntry.parsedCid ?? buildCachedCid(cachedEntry.hash, cachedEntry.key) ?? null)
          : null;
        if (cachedEntry && cachedCid) {
          cachedEntry.parsedCid = cachedCid;
        }

        sub = {
          unsubscribe,
          callbacks: new Set([callback]),
          currentHash: cachedEntry?.hash ?? null,
          currentKey: cachedEntry?.key ?? null,
          currentCid: cachedCid,
          currentVisibility: cachedEntry ? {
            visibility: cachedEntry.visibility,
            encryptedKey: cachedEntry.encryptedKey,
            keyId: cachedEntry.keyId,
            selfEncryptedKey: cachedEntry.selfEncryptedKey,
            selfEncryptedLinkKey: cachedEntry.selfEncryptedLinkKey,
          } : null,
          latestCreatedAt: cachedEntry?.created_at ?? 0,
          latestEventId: cachedEntry?.eventId ?? null,
        };
        subscriptions.set(key, sub);

        // Fire callback immediately with cached value if available
        if (cachedCid) {
          callback(
            cachedCid,
            sub.currentVisibility ?? undefined,
            {
              updatedAt: sub.latestCreatedAt,
              eventId: sub.latestEventId ?? undefined,
            }
          );
        }
      }

      // Return unsubscribe function
      return () => {
        const subEntry = subscriptions.get(key);
        if (!subEntry) return;

        subEntry.callbacks.delete(callback);

        // If no more callbacks, close the subscription
        if (subEntry.callbacks.size === 0) {
          subEntry.unsubscribe();
          subscriptions.delete(key);
        }
      };
    },

    /**
     * Publish/update a pointer
     * Handles all visibility types: public, link-visible, private
     * Updates local cache immediately (optimistic), then publishes to network.
     * @param key - The key to publish to
     * @param rootCid - The CID to publish (with encryption key if encrypted)
     * @param options - Publish options (visibility, linkKey, labels)
     * @returns Result with success status and linkKey (for link-visible)
     */
    async publish(key: string, rootCid: CID, options?: PublishOptions): Promise<PublishResult> {
      const parsed = parseKey(key);
      if (!parsed) return { success: false };

      const { npubStr, treeName } = parsed;
      const pubkey = getPubkey();

      if (!pubkey) return { success: false };

      const visibilityType = options?.visibility ?? 'public';
      const hashHex = toHex(rootCid.hash);
      const chkKey = rootCid.key; // Raw encryption key (Uint8Array)
      const chkKeyHex = chkKey ? toHex(chkKey) : undefined;
      const now = Math.floor(Date.now() / 1000);
      const publishCreatedAt = nextReplaceableCreatedAt(key, npubStr, treeName, now);
      const publishMs = Math.max(Date.now(), publishCreatedAt * 1000);

      // Build visibility info for caches and tags
      const visibilityInfo: SubscribeVisibilityInfo = { visibility: visibilityType };
      let resultLinkKey: Uint8Array | undefined;

      // Build nostr event tags
      const tags: string[][] = [
        ['d', treeName],
        ['l', HASHTREE_LABEL],
        ['hash', hashHex],
        ['ms', String(publishMs)],
      ];

      // Add directory prefix labels for discoverability
      const parts = treeName.split('/');
      for (let i = 1; i < parts.length; i++) {
        const prefix = parts.slice(0, i).join('/');
        tags.push(['l', prefix]);
      }

      // Add extra labels if provided
      if (options?.labels) {
        for (const label of options.labels) {
          tags.push(['l', label]);
        }
      }
      const allLabels = uniqueLabels(tags.filter(tag => tag[0] === 'l').map(tag => tag[1]!));

      // Handle visibility-specific encryption and tags
      if (chkKey) {
        switch (visibilityType) {
          case 'public':
            // Plaintext key - anyone can access
            tags.push(['key', chkKeyHex!]);
            visibilityInfo.encryptedKey = undefined;
            visibilityInfo.keyId = undefined;
            visibilityInfo.selfEncryptedKey = undefined;
            break;

          case 'link-visible': {
            // Mask the object key with the link secret.
            const linkKey = options?.linkKey ?? generateLinkKey(chkKey.length === 32 ? 32 : 33);
            resultLinkKey = linkKey;
            const encryptedKey = encryptKeyForLink(chkKey, linkKey);
            const keyId = await computeKeyId(linkKey);
            const encryptedKeyHex = toHex(encryptedKey);
            const keyIdHex = toHex(keyId);
            tags.push(['encryptedKey', encryptedKeyHex]);
            tags.push(['keyId', keyIdHex]);
            visibilityInfo.encryptedKey = encryptedKeyHex;
            visibilityInfo.keyId = keyIdHex;

            if (visibility?.encrypt) {
              // Encrypt contentKey to self (so owner can always access without linkKey)
              try {
                const selfEncrypted = await visibility.encrypt(chkKey, pubkey);
                tags.push(['selfEncryptedKey', selfEncrypted]);
                visibilityInfo.selfEncryptedKey = selfEncrypted;
              } catch (e) {
                console.error('Failed to self-encrypt content key:', e);
              }

              // Encrypt linkKey to self for URL recovery (so owner can share URLs easily)
              try {
                const selfEncryptedLinkKey = await visibility.encrypt(linkKey, pubkey);
                tags.push(['selfEncryptedLinkKey', selfEncryptedLinkKey]);
                visibilityInfo.selfEncryptedLinkKey = selfEncryptedLinkKey;
              } catch (e) {
                console.error('Failed to self-encrypt link key:', e);
              }
            }
            break;
          }

          case 'private': {
            // Encrypt key to self using NIP-44
            if (!visibility?.encrypt) {
              console.error('Cannot publish private tree: no encrypt callback provided');
              return { success: false };
            }
            try {
              const selfEncrypted = await visibility.encrypt(chkKey, pubkey);
              tags.push(['selfEncryptedKey', selfEncrypted]);
              visibilityInfo.selfEncryptedKey = selfEncrypted;
            } catch (e) {
              console.error('Failed to encrypt key:', e);
              return { success: false };
            }
            break;
          }
        }
      }

      // 1. Update local caches FIRST (optimistic update for instant UI)
      const cachedCid = visibilityType === 'public'
        ? cid(rootCid.hash, chkKey)
        : cid(rootCid.hash);

      const nextEntry: CachedListEntry = {
        hash: hashHex,
        visibility: visibilityType,
        labels: allLabels,
        key: visibilityType === 'public' ? chkKeyHex : undefined,
        encryptedKey: visibilityInfo.encryptedKey,
        keyId: visibilityInfo.keyId,
        selfEncryptedKey: visibilityInfo.selfEncryptedKey,
        selfEncryptedLinkKey: visibilityInfo.selfEncryptedLinkKey,
        created_at: publishCreatedAt,
        eventId: undefined,
        parsedCid: cachedCid,
      };

      // Update local list cache (persists even without active subscription)
      setLocalListCacheEntry(npubStr, treeName, nextEntry);

      // Update active subscription state
      const sub = subscriptions.get(key);
      if (sub) {
        sub.currentHash = hashHex;
        sub.currentKey = visibilityType === 'public' ? chkKeyHex || null : null;
        sub.currentCid = rootCid;
        sub.latestCreatedAt = publishCreatedAt;
        sub.latestEventId = null;
        sub.currentVisibility = visibilityInfo;
        // Notify callbacks with CID
        for (const cb of sub.callbacks) {
          try {
            cb(rootCid, visibilityInfo);
          } catch (e) {
            console.error('Resolver callback error:', e);
          }
        }
      }

      // Update active list subscriptions
      const listSub = listSubscriptions.get(npubStr);
      if (listSub) {
        const existingEntry = listSub.entriesByDTag.get(treeName);
        const existingWasDeleted = existingEntry && !existingEntry.hash;
        const timeDiff = existingEntry ? now - existingEntry.created_at : 0;

        // Skip if this would undelete a recently-deleted entry (within 30 seconds)
        if (existingWasDeleted && hashHex && timeDiff < 30) {
          // Blocked stale undelete
        } else {
          listSub.entriesByDTag.set(treeName, nextEntry);
          listSub.emitNow();
        }
      }

      // 2. Publish to network
      try {
        const success = await nostrPublish({
          kind: HASHTREE_ROOT_KIND,
          content: '',
          tags,
          created_at: publishCreatedAt,
        });
        if (!success) {
          return { success: false, linkKey: resultLinkKey };
        }
      } catch (e) {
        console.error('Failed to publish to nostr:', e);
        return { success: false, linkKey: resultLinkKey };
      }

      return { success: true, linkKey: resultLinkKey };
    },

    /**
     * List all trees for a user.
     * Streams results as they arrive - returns unsubscribe function.
     * Caller decides when to stop listening.
     * Supports multiple subscribers per npub - all callbacks receive updates.
     */
    list(prefix: string, callback: (entries: RefResolverListEntry[]) => void): () => void {
      const slashIdx = prefix.indexOf('/');
      const npubStr = slashIdx === -1 ? prefix : prefix.slice(0, slashIdx);
      if (!npubStr) {
        callback([]);
        return () => {};
      }

      const pubkey = decodeNpub(npubStr);
      if (!pubkey) {
        callback([]);
        return () => {};
      }

      // Check if we already have a subscription for this npub
      const existingSub = listSubscriptions.get(npubStr);

      if (existingSub) {
        // Add callback to existing subscription
        existingSub.callbacks.add(callback);

        // Fire immediately with current state
        callback(buildListResult(npubStr, existingSub.entriesByDTag));

        // Return unsubscribe that removes this callback
        return () => {
          existingSub.callbacks.delete(callback);
          // If no more callbacks, clean up the subscription
          if (existingSub.callbacks.size === 0) {
            existingSub.stop();
            listSubscriptions.delete(npubStr);
          }
        };
      }

      // Create new subscription
      const entriesByDTag = new Map<string, CachedListEntry>();
      const callbacks = new Set<(entries: RefResolverListEntry[]) => void>([callback]);

      // Pre-populate from local cache (for instant display of locally-created trees)
      const cachedEntries = localListCache.get(npubStr);
      if (cachedEntries) {
        for (const [treeName, entry] of cachedEntries) {
          entriesByDTag.set(treeName, entry);
        }
      }

      let stopped = false;
      let dirty = false;
      let flushScheduled = false;

      const emitCurrentState = () => {
        dirty = false;
        const result = buildListResult(npubStr, entriesByDTag);
        // Notify ALL callbacks
        for (const cb of callbacks) {
          try {
            cb(result);
          } catch (e) {
            console.error('List callback error:', e);
          }
        }
      };

      const scheduleEmit = () => {
        dirty = true;
        if (flushScheduled || stopped) return;
        flushScheduled = true;
        queueMicrotask(() => {
          flushScheduled = false;
          if (stopped || !dirty || callbacks.size === 0) return;
          emitCurrentState();
        });
      };

      // Emit cached entries immediately if any
      if (entriesByDTag.size > 0) {
        emitCurrentState();
      }

      const unsubscribe = nostrSubscribe(
        {
          kinds: [...HASHTREE_ROOT_KINDS],
          authors: [pubkey],
          '#l': [HASHTREE_LABEL],
        },
        (event) => {
          if (stopped) return;
          if (event.pubkey !== pubkey || !isHashtreeRootKind(event.kind)) return;

          const tags = extractEventTags(event);
          if (!tags.hasHashtreeLabel) return;
          const dTag = tags.dTag;
          if (!dTag) return;

          const existing = entriesByDTag.get(dTag);
          const eventTime = event.created_at || 0;

          if (existing) {
            if (existing.eventId && event.id === existing.eventId) return;
            const eventOrder = compareReplaceableEventOrder(
              eventTime,
              event.id ?? null,
              existing.created_at,
              existing.eventId,
            );
            if (eventOrder < 0) return;

            const parsed = parseHashAndVisibilityFromTags(event, tags);
            const hasHash = !!parsed?.hash;
            const existingIsDeleted = !existing.hash;
            const timeDiff = eventTime - existing.created_at;

            // Block stale events from "undeleting" within 30 seconds
            if (existingIsDeleted && hasHash && timeDiff < 30) {
              return;
            }
            if (eventOrder === 0 && existing.hash === (parsed?.hash ?? '')) return;

            if (!verifyRootEventSignature(event)) return;

            const entryData: CachedListEntry = {
              hash: parsed?.hash ?? '',
              visibility: parsed?.visibility ?? 'public',
              labels: parsed?.labels,
              key: parsed?.key,
              encryptedKey: parsed?.encryptedKey,
              keyId: parsed?.keyId,
              selfEncryptedKey: parsed?.selfEncryptedKey,
              selfEncryptedLinkKey: parsed?.selfEncryptedLinkKey,
              created_at: eventTime,
              eventId: event.id,
              parsedCid: parsed?.parsedCid,
            };
            entriesByDTag.set(dTag, entryData);
            setLocalListCacheEntry(npubStr, dTag, entryData);
            scheduleEmit();
            return;
          }

          const parsed = parseHashAndVisibilityFromTags(event, tags);
          if (!verifyRootEventSignature(event)) return;

          const entryData: CachedListEntry = {
            hash: parsed?.hash ?? '',
            visibility: parsed?.visibility ?? 'public',
            labels: parsed?.labels,
            key: parsed?.key,
            encryptedKey: parsed?.encryptedKey,
            keyId: parsed?.keyId,
            selfEncryptedKey: parsed?.selfEncryptedKey,
            selfEncryptedLinkKey: parsed?.selfEncryptedLinkKey,
            created_at: eventTime,
            eventId: event.id,
            parsedCid: parsed?.parsedCid,
          };
          entriesByDTag.set(dTag, entryData);

          // Also update localListCache so subscribe() can find this data
          // This enables cross-function caching: list() receives data, subscribe() can use it
          setLocalListCacheEntry(npubStr, dTag, entryData);

          scheduleEmit();
        }
      );

      const stopSub = () => {
        if (stopped) return;
        stopped = true;
        dirty = false;
        unsubscribe();
      };

      // Register this list subscription
      listSubscriptions.set(npubStr, {
        npub: npubStr,
        entriesByDTag,
        callbacks,
        emitNow: emitCurrentState,
        stop: stopSub,
      });

      return () => {
        callbacks.delete(callback);
        if (callbacks.size === 0) {
          stopSub();
          listSubscriptions.delete(npubStr);
        }
      };
    },

    /**
     * Stop all subscriptions
     */
    stop(): void {
      for (const [, sub] of subscriptions) {
        sub.unsubscribe();
      }
      subscriptions.clear();
      for (const [, listSub] of listSubscriptions) {
        listSub.stop();
      }
      listSubscriptions.clear();
    },

    /**
     * Delete a tree by publishing event without hash tag
     * This nullifies the tree - it will be filtered from list results
     */
    async delete(key: string): Promise<boolean> {
      const parsed = parseKey(key);
      if (!parsed) return false;

      const { npubStr, treeName } = parsed;
      const pubkey = getPubkey();
      if (!pubkey) return false;

      const now = Math.floor(Date.now() / 1000);
      const deleteCreatedAt = nextReplaceableCreatedAt(key, npubStr, treeName, now + 1);
      const deleteMs = Math.max(Date.now(), deleteCreatedAt * 1000);

      const deletedEntry: CachedListEntry = {
        hash: '', // Empty hash marks as deleted
        visibility: 'public',
        key: undefined,
        created_at: deleteCreatedAt,
        eventId: undefined,
      };

      // Update local list cache with empty hash (marks as deleted)
      setLocalListCacheEntry(npubStr, treeName, deletedEntry);

      // Update active subscription state
      const sub = subscriptions.get(key);
      if (sub) {
        sub.currentHash = null;
        sub.currentKey = null;
        sub.currentCid = null;
        sub.latestCreatedAt = deleteCreatedAt;
        sub.latestEventId = null;
        sub.currentVisibility = null;
        // Notify callbacks with null CID
        for (const cb of sub.callbacks) {
          try {
            cb(null);
          } catch (e) {
            console.error('Resolver callback error:', e);
          }
        }
      }

      // Update active list subscriptions - set hash to empty and emit
      const listSub = listSubscriptions.get(npubStr);
      if (listSub) {
        listSub.entriesByDTag.set(treeName, deletedEntry);
        listSub.emitNow();
      }

      // 2. Publish to Nostr - event without hash tag
      // Use now + 1 to ensure delete timestamp is strictly higher than any create event
      // This is critical for NIP-01: when timestamps are equal, the lowest event ID wins.
      nostrPublish({
        kind: HASHTREE_ROOT_KIND,
        content: '',
        tags: [
          ['d', treeName],
          ['l', HASHTREE_LABEL],
          ['ms', String(deleteMs)],
          // No hash tag = deleted
        ],
        created_at: deleteCreatedAt,
      }).catch(e => console.error('Failed to publish delete to nostr:', e));

      return true;
    },

    /**
     * Inject a local list entry (for instant UI updates)
     * This updates the local cache to make trees appear immediately.
     */
    injectListEntry(entry: RefResolverListEntry): void {
      const parts = entry.key.split('/');
      if (parts.length !== 2) return;
      const [npubStr, treeName] = parts as [string, string];

      const now = Math.floor(Date.now() / 1000);
      const hashHex = toHex(entry.cid.hash);
      const hasHash = !!hashHex;
      const injectedCreatedAt = nextReplaceableCreatedAt(entry.key, npubStr, treeName, now);

      const existing = localListCache.get(npubStr)?.get(treeName);
      const existingWasDeletedCache = existing && !existing.hash;
      const timeDiffCache = existing ? now - existing.created_at : 0;

      // Skip if this would undelete a recently-deleted entry (within 30 seconds)
      if (existingWasDeletedCache && hasHash && timeDiffCache < 30) {
        return;
      }

      const injectedEntry: CachedListEntry = {
        hash: hashHex,
        visibility: entry.visibility ?? 'public',
        labels: entry.labels,
        key: entry.cid.key ? toHex(entry.cid.key) : undefined,
        encryptedKey: entry.encryptedKey,
        keyId: entry.keyId,
        selfEncryptedKey: entry.selfEncryptedKey,
        selfEncryptedLinkKey: entry.selfEncryptedLinkKey,
        created_at: injectedCreatedAt,
        eventId: undefined,
        parsedCid: entry.cid,
      };

      if (!existing || compareReplaceableEventOrder(injectedCreatedAt, null, existing.created_at, existing.eventId) >= 0) {
        setLocalListCacheEntry(npubStr, treeName, injectedEntry);
      }

      // If there's an active list subscription for this npub, update it too
      const listSub = listSubscriptions.get(npubStr);
      if (listSub) {
        const existingSub = listSub.entriesByDTag.get(treeName);
        const existingWasDeleted = existingSub && !existingSub.hash;
        const timeDiff = existingSub ? now - existingSub.created_at : 0;

        // Skip if this would undelete a recently-deleted entry (within 30 seconds)
        if (existingWasDeleted && hasHash && timeDiff < 30) {
          return;
        }

        if (!existingSub || compareReplaceableEventOrder(injectedCreatedAt, null, existingSub.created_at, existingSub.eventId) >= 0) {
          listSub.entriesByDTag.set(treeName, injectedEntry);
          listSub.emitNow();
        }
      }
    },
  };
}
