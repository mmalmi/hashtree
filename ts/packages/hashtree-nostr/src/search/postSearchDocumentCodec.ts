import type { RankedSearchDocument } from '@hashtree/index';
import type { StoredNostrEvent as RawEvent } from '../events.js';
import { POST_SEARCH_DOCUMENT_FORMAT } from './postSearchCatalogConstants.js';

const HEX_64 = /^[0-9a-f]{64}$/;

export interface StoredPostSearchDocument {
  format: typeof POST_SEARCH_DOCUMENT_FORMAT;
  event: RawEvent;
}

export function parseStoredPostSearchDocument(
  raw: string | undefined,
): StoredPostSearchDocument | null {
  if (!raw) {
    return null;
  }
  try {
    const value = JSON.parse(raw) as Partial<StoredPostSearchDocument>;
    if (value.format !== POST_SEARCH_DOCUMENT_FORMAT || !isRawSearchableEvent(value.event)) {
      return null;
    }
    return { format: POST_SEARCH_DOCUMENT_FORMAT, event: normalizeSearchableEvent(value.event) };
  } catch {
    return null;
  }
}

/** Canonical v4/v5 document projection shared by every immutable post-search builder. */
export function createPostSearchDocument(
  rawEvent: RawEvent,
  names: readonly string[] = [],
): RankedSearchDocument {
  const event = normalizeSearchableEvent(rawEvent);
  const title = tagValues(event.tags, ['subject', 'summary', 'title']);
  const hashtags = tagValues(event.tags, ['t']).map((hashtag) => `#${hashtag.replace(/^#/, '')}`);
  const author = [event.pubkey, ...names.map((name) => name.trim()).filter(Boolean)];
  const value: StoredPostSearchDocument = { format: POST_SEARCH_DOCUMENT_FORMAT, event };
  return {
    id: event.id,
    fields: { author, content: event.content, hashtags, title },
    createdAt: event.created_at,
    value: JSON.stringify(value),
  };
}

function normalizeSearchableEvent(event: RawEvent): RawEvent {
  if (!isRawSearchableEvent(event)) {
    throw new Error('Invalid searchable Nostr event');
  }
  return {
    id: event.id.toLowerCase(),
    pubkey: event.pubkey.toLowerCase(),
    created_at: event.created_at,
    kind: event.kind,
    tags: event.tags.map((tag) => tag.map(String)),
    content: event.content,
    sig: event.sig,
  };
}

function isRawSearchableEvent(value: unknown): value is RawEvent {
  if (typeof value !== 'object' || value === null || Array.isArray(value)) {
    return false;
  }
  const v = value as Record<string, unknown>;
  return typeof v.id === 'string'
    && HEX_64.test(v.id.toLowerCase())
    && typeof v.pubkey === 'string'
    && HEX_64.test(v.pubkey.toLowerCase())
    && typeof v.created_at === 'number'
    && Number.isInteger(v.created_at)
    && v.created_at >= 0
    && typeof v.kind === 'number'
    && Number.isInteger(v.kind)
    && v.kind >= 0
    && v.kind <= 65_535
    && Array.isArray(v.tags)
    && v.tags.every((tag) => Array.isArray(tag) && tag.every((item) => typeof item === 'string'))
    && typeof v.content === 'string'
    && typeof v.sig === 'string';
}

function tagValues(tags: readonly string[][], names: readonly string[]): string[] {
  const allowed = new Set(names);
  return tags
    .filter((tag) => allowed.has(tag[0]!) && tag[1]?.trim())
    .map((tag) => tag[1]!.trim());
}
