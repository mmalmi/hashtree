import type { RankedSearchDocument } from '@hashtree/index';
import type { StoredNostrEvent as RawEvent } from '../events.js';
import { POST_SEARCH_DOCUMENT_FORMAT } from './postSearchCatalogConstants.js';
import { classifyPostTopics, extractStemTokens } from './postSearchTextEnrichment.js';

function tagValues(tags: readonly string[][], names: readonly string[]): string[] {
  const allowed = new Set(names);
  return tags
    .filter((tag) => allowed.has(tag[0]) && tag[1]?.trim())
    .map((tag) => tag[1].trim());
}

function mediaAltValues(tags: readonly string[][]): string[] {
  const out: string[] = [];
  for (const tag of tags) {
    if (tag[0] === 'alt' && tag[1]?.trim()) {
      out.push(tag[1].trim());
    } else if (tag[0] === 'imeta') {
      for (const item of tag.slice(1)) {
        if (item.startsWith('alt ')) {
          const text = item.slice(4).trim();
          if (text) {out.push(text);}
        }
      }
    }
  }
  return out;
}

/** Enriched routed document projection adding media alt descriptions, stems/lemmas, and topic tags. */
export function createEnrichedPostSearchDocument(
  rawEvent: RawEvent,
  names: readonly string[] = [],
): RankedSearchDocument {
  const event: RawEvent = {
    id: rawEvent.id.toLowerCase(),
    pubkey: rawEvent.pubkey.toLowerCase(),
    created_at: rawEvent.created_at,
    kind: rawEvent.kind,
    tags: rawEvent.tags.map((tag) => tag.map(String)),
    content: rawEvent.content,
    sig: rawEvent.sig,
  };
  const title = tagValues(event.tags, ['subject', 'summary', 'title']);
  const altDescriptions = mediaAltValues(event.tags);
  const hashtags = tagValues(event.tags, ['t']).map((hashtag) => `#${hashtag.replace(/^#/, '')}`);
  const author = [event.pubkey, ...names.map((name) => name.trim()).filter(Boolean)];
  const content = altDescriptions.length > 0 ? [event.content, ...altDescriptions] : event.content;
  const stems = extractStemTokens([event.content, ...altDescriptions, ...title, ...hashtags]);
  const topics = classifyPostTopics(event);
  return {
    id: event.id,
    fields: { author, content, hashtags, stems, title, topics },
    createdAt: event.created_at,
    value: JSON.stringify({ format: POST_SEARCH_DOCUMENT_FORMAT, event }),
  };
}
