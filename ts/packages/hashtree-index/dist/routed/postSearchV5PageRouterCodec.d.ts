import { type CID, type Link, type Store } from '@hashtree/core';
import { POST_SEARCH_V5_PACKED_PAGE_FORMAT, type PostSearchV5PackedPageKind } from './postSearchV5PackedPage.js';
import type { PostSearchV5PageDescriptor, PostSearchV5PageRouterExpected, PostSearchV5PageRouterSummary } from './postSearchV5PageRouter.js';
export declare const POST_SEARCH_V5_PAGE_ROUTER_FORMAT: "iris-social/post-search-v5-page-router@1";
export declare const POST_SEARCH_V5_PAGE_ROUTER_MAX_METADATA_BYTES = 1048576;
export declare const POST_SEARCH_V5_PAGE_ROUTER_MAX_CHILDREN = 128;
export declare const POST_SEARCH_V5_PAGE_ROUTER_MAX_HEIGHT = 52;
export interface WirePageDescriptor {
    minKey: string;
    maxKey: string;
    root: string;
    byteLength: number;
    entryCount: number;
}
export interface WireNodeDescriptor {
    minKey: string;
    maxKey: string;
    root: string;
    height: number;
    pageCount: number;
    routerNodeCount: number;
    reachableNodeCount: number;
}
export interface PageRouterLeafIndex {
    format: typeof POST_SEARCH_V5_PAGE_ROUTER_FORMAT;
    packedPageFormat: typeof POST_SEARCH_V5_PACKED_PAGE_FORMAT;
    pageKind: PostSearchV5PackedPageKind;
    kind: 'leaf';
    height: 0;
    minKey: string;
    maxKey: string;
    pageCount: number;
    routerNodeCount: number;
    reachableNodeCount: number;
    children: WirePageDescriptor[];
}
export interface PageRouterInternalIndex {
    format: typeof POST_SEARCH_V5_PAGE_ROUTER_FORMAT;
    packedPageFormat: typeof POST_SEARCH_V5_PACKED_PAGE_FORMAT;
    pageKind: PostSearchV5PackedPageKind;
    kind: 'internal';
    height: number;
    minKey: string;
    maxKey: string;
    pageCount: number;
    routerNodeCount: number;
    reachableNodeCount: number;
    children: WireNodeDescriptor[];
}
export type PageRouterIndex = PageRouterLeafIndex | PageRouterInternalIndex;
export declare function leafIndex(pageKind: PostSearchV5PackedPageKind, children: WirePageDescriptor[]): PageRouterLeafIndex;
export declare function internalIndex(pageKind: PostSearchV5PackedPageKind, children: WireNodeDescriptor[]): PageRouterInternalIndex;
export declare function parseIndex(bytes: Uint8Array): PageRouterIndex;
export declare function assertNodeDescriptor(index: PageRouterIndex, expected: PostSearchV5PageRouterSummary): void;
export declare function assertExpected(summary: PostSearchV5PageRouterSummary, expected: PostSearchV5PageRouterExpected): void;
export declare function nodeSummary(root: CID, index: PageRouterIndex): PostSearchV5PageRouterSummary;
export declare function toWirePage(descriptor: PostSearchV5PageDescriptor): WirePageDescriptor;
export declare function fromWirePage(descriptor: WirePageDescriptor): PostSearchV5PageDescriptor;
export declare function toWireNode(summary: PostSearchV5PageRouterSummary): WireNodeDescriptor;
export declare function fromWireNode(descriptor: WireNodeDescriptor, pageKind: PostSearchV5PackedPageKind): PostSearchV5PageRouterSummary;
export declare function canEncodeLeaf(pageKind: PostSearchV5PackedPageKind, children: readonly PostSearchV5PageDescriptor[]): boolean;
export declare function canEncodeInternal(children: readonly PostSearchV5PageRouterSummary[]): boolean;
export declare function encodeIndex(index: PageRouterIndex): Uint8Array;
export declare const ROUTER_INDEX_ENVELOPE_OVERHEAD_BYTES = 512;
export declare function wireJsonByteLength(value: unknown): number;
export declare function childName(kind: PageRouterIndex['kind'], index: number): string;
export declare function containingChild(children: ReadonlyArray<{
    minKey: string;
    maxKey: string;
}>, key: string): number;
export declare function intersects(leftMin: string, leftMax: string, rightMin: string, rightMax: string): boolean;
export declare function readPublicBlock(store: Store, root: CID, maximum: number, label: string): Promise<Uint8Array>;
export declare function assertCanonicalLink(link: Link): void;
export declare function assertPublicCid(value: unknown, label: string): CID;
export declare function publicCid(value: unknown, label: string): CID;
export declare function boundedKey(value: unknown, label: string): string;
export declare function queryKey(value: unknown, label: string): string;
export declare function boundedInteger(value: unknown, minimum: number, maximum: number, label: string): number;
export declare function safeAdd(left: number, right: number): number;
export declare function asAsync<T>(values: Iterable<T> | AsyncIterable<T>): AsyncGenerator<T>;
export declare function isRecord(value: unknown): value is Record<string, unknown>;
export declare function checkedPageKind(value: unknown): PostSearchV5PackedPageKind;
export declare function compareText(left: string, right: string): number;
export declare function equalBytes(left: Uint8Array, right: Uint8Array): boolean;
//# sourceMappingURL=postSearchV5PageRouterCodec.d.ts.map