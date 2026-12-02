import { POST_SEARCH_V5_PACKED_PAGE_MAX_BYTES, decodePostSearchV5PackedPage, } from './postSearchV5PackedPage.js';
import { readPublicBlock } from './postSearchV5PageRouterCodec.js';
export function createRoutedLookupCache() {
    return { nodes: new Map(), pages: new Map() };
}
export function hashCacheKey(hash) {
    let out = '';
    for (const byte of hash) {
        out += byte.toString(16).padStart(2, '0');
    }
    return out;
}
/** Coalesce concurrent reads for the same immutable block hash without retaining pages past completion. */
export function coalesceRoutedLookup(inFlight, key, load) {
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
export async function readRoutedPage(store, pageKind, descriptor) {
    const bytes = await readPublicBlock(store, descriptor.root, POST_SEARCH_V5_PACKED_PAGE_MAX_BYTES, 'packed page');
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
//# sourceMappingURL=postSearchV5PageRouterCache.js.map