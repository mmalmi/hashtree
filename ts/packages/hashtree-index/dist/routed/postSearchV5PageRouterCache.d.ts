import type { Store } from '@hashtree/core';
import { type PostSearchV5PackedPageKind } from './postSearchV5PackedPage.js';
import type { PostSearchV5PageDescriptor, PostSearchV5RoutedPage } from './postSearchV5PageRouter.js';
export interface RoutedLookupCache<TNode, TPage> {
    nodes: Map<string, Promise<TNode>>;
    pages: Map<string, Promise<TPage>>;
}
export declare function createRoutedLookupCache<TNode, TPage>(): RoutedLookupCache<TNode, TPage>;
export declare function hashCacheKey(hash: Uint8Array): string;
/** Coalesce concurrent reads for the same immutable block hash without retaining pages past completion. */
export declare function coalesceRoutedLookup<T>(inFlight: Map<string, Promise<T>>, key: string, load: () => Promise<T>): Promise<T>;
export declare function readRoutedPage(store: Store, pageKind: PostSearchV5PackedPageKind, descriptor: PostSearchV5PageDescriptor): Promise<PostSearchV5RoutedPage>;
//# sourceMappingURL=postSearchV5PageRouterCache.d.ts.map