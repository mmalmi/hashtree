import { type CID, type Store } from '@hashtree/core';
import { type PostSearchV5PackedPage, type PostSearchV5PackedPageKind } from './postSearchV5PackedPage.js';
export { POST_SEARCH_V5_PAGE_ROUTER_FORMAT, POST_SEARCH_V5_PAGE_ROUTER_MAX_CHILDREN, POST_SEARCH_V5_PAGE_ROUTER_MAX_HEIGHT, POST_SEARCH_V5_PAGE_ROUTER_MAX_METADATA_BYTES, } from './postSearchV5PageRouterCodec.js';
export interface PostSearchV5PageDescriptor {
    minKey: string;
    maxKey: string;
    root: CID;
    byteLength: number;
    entryCount: number;
}
export interface PostSearchV5PageRouterSummary {
    root: CID;
    pageKind: PostSearchV5PackedPageKind;
    minKey: string;
    maxKey: string;
    height: number;
    pageCount: number;
    routerNodeCount: number;
    reachableNodeCount: number;
}
export interface PostSearchV5RoutedPage {
    descriptor: PostSearchV5PageDescriptor;
    page: PostSearchV5PackedPage;
}
export interface PostSearchV5PageRouter extends PostSearchV5PageRouterSummary {
    lookupPage(key: string): Promise<PostSearchV5RoutedPage | null>;
    rangePages(minKey: string, maxKey: string): AsyncGenerator<PostSearchV5RoutedPage>;
}
export interface PostSearchV5VerifiedPageRouter extends PostSearchV5PageRouterSummary {
    verifiedPageCount: number;
    verifiedReachableNodeCount: number;
}
export type PostSearchV5PageRouterExpected = Partial<Omit<PostSearchV5PageRouterSummary, 'root'>>;
export interface PostSearchV5PageRouterWriter {
    append(descriptor: PostSearchV5PageDescriptor): Promise<void>;
    appendPage(bytes: Uint8Array): Promise<PostSearchV5PageDescriptor>;
    finish(): Promise<PostSearchV5PageRouterSummary>;
}
/** Create an incremental router writer. Callers must await each append before the next operation. */
export declare function createPostSearchV5PageRouterWriter(store: Store, pageKind: PostSearchV5PackedPageKind): PostSearchV5PageRouterWriter;
/**
 * Build a deterministic authenticated router with bounded memory. Descriptors are
 * consumed once in sorted order and only one bounded pending group is retained
 * per tree height.
 */
export declare function writePostSearchV5PageRouter(store: Store, pageKind: PostSearchV5PackedPageKind, descriptors: Iterable<PostSearchV5PageDescriptor> | AsyncIterable<PostSearchV5PageDescriptor>): Promise<PostSearchV5PageRouterSummary>;
/** Open the root strictly, then verify only the logarithmic path(s) a query touches. */
export declare function openPostSearchV5PageRouter(store: Store, root: CID, expected?: PostSearchV5PageRouterExpected): Promise<PostSearchV5PageRouter>;
/** Traverse and verify the complete public DAG for a publication/capacity gate. */
export declare function readPostSearchV5PageRouter(store: Store, root: CID, expected?: PostSearchV5PageRouterExpected): Promise<PostSearchV5VerifiedPageRouter>;
//# sourceMappingURL=postSearchV5PageRouter.d.ts.map