import type { Store } from '@hashtree/core';
import {
  POST_SEARCH_V5_PACKED_PAGE_MAX_BYTES,
  decodePostSearchV5PackedPage,
  type PostSearchV5PackedPageKind,
} from './postSearchV5PackedPage.js';
import { readPublicBlock } from './postSearchV5PageRouterCodec.js';
import type {
  PostSearchV5PageDescriptor,
  PostSearchV5RoutedPage,
} from './postSearchV5PageRouter.js';

export interface RoutedLookupCache<TNode, TPage> {
  nodes: Map<string, Promise<TNode>>;
  pages: Map<string, Promise<TPage>>;
}

export function createRoutedLookupCache<TNode, TPage>(): RoutedLookupCache<TNode, TPage> {
  return { nodes: new Map(), pages: new Map() };
}

export function hashCacheKey(hash: Uint8Array): string {
  let out = '';
  for (const byte of hash) {
    out += byte.toString(16).padStart(2, '0');
  }
  return out;
}

/** Coalesce concurrent reads for the same immutable block hash without retaining pages past completion. */
export function coalesceRoutedLookup<T>(
  inFlight: Map<string, Promise<T>>,
  key: string,
  load: () => Promise<T>,
): Promise<T> {
  const existing = inFlight.get(key);
  if (existing) {
    return existing;
  }
  const pending = load();
  inFlight.set(key, pending);
  void pending.finally(() => {
    if (inFlight.get(key) === pending) {
      inFlight.delete(key);
    }
  }).catch(() => undefined);
  return pending;
}

export async function readRoutedPage(
  store: Store,
  pageKind: PostSearchV5PackedPageKind,
  descriptor: PostSearchV5PageDescriptor,
): Promise<PostSearchV5RoutedPage> {
  const bytes = await readPublicBlock(store, descriptor.root,
    POST_SEARCH_V5_PACKED_PAGE_MAX_BYTES, 'packed page');
  if (bytes.length !== descriptor.byteLength) {
    throw new Error('Post-search v5 routed page byte length is inconsistent');
  }
  const page = decodePostSearchV5PackedPage(bytes);
  if (page.kind !== pageKind) {
    throw new Error('Post-search v5 routed page kind is inconsistent');
  }
  const first = page.entries[0];
  const last = page.entries.at(-1);
  if (page.entries.length !== descriptor.entryCount || !first || !last
    || first[0] !== descriptor.minKey || last[0] !== descriptor.maxKey) {
    throw new Error('Post-search v5 routed page coverage is inconsistent');
  }
  return { descriptor, page };
}
