import { type CID, type Store } from '@hashtree/core';
export declare const POST_SEARCH_V5_PACKED_PAGE_FORMAT: "iris-social/post-search-v5-packed-page@1";
export declare const POST_SEARCH_V5_PACKED_PAGE_MAX_BYTES = 1048576;
export declare const POST_SEARCH_V5_PACKED_PAGE_MAX_ENTRIES = 16384;
export declare const POST_SEARCH_V5_PACKED_PAGE_MAX_KEY_BYTES = 4096;
export declare const POST_SEARCH_V5_PACKED_PAGE_MAX_VALUE_BYTES = 262144;
export declare const POST_SEARCH_V5_PACKED_PAGE_HEADER_BYTES = 20;
export type PostSearchV5PackedPageKind = 'documents' | 'postings' | 'terms' | 'visibility';
export type PostSearchV5PackedPageEntry = readonly [key: string, value: string];
export interface PostSearchV5PackedPage {
    format: typeof POST_SEARCH_V5_PACKED_PAGE_FORMAT;
    kind: PostSearchV5PackedPageKind;
    entries: readonly PostSearchV5PackedPageEntry[];
}
export interface PostSearchV5WrittenPackedPage {
    root: CID;
    stored: boolean;
    byteLength: number;
    entryCount: number;
}
/** Exact encoded contribution of one entry, including its two length fields. */
export declare function postSearchV5PackedPageEntryByteLength(key: string, value: string): number;
/** Encode one canonical page. Entries are sorted by key so input order cannot affect its CID. */
export declare function encodePostSearchV5PackedPage(kind: PostSearchV5PackedPageKind, entries: readonly PostSearchV5PackedPageEntry[]): Uint8Array;
/** Decode and validate a canonical page. Malformed or noncanonical bytes are never accepted. */
export declare function decodePostSearchV5PackedPage(bytes: Uint8Array): PostSearchV5PackedPage;
/** Store exactly one raw Hashtree block for one page. */
export declare function writePostSearchV5PackedPage(store: Store, kind: PostSearchV5PackedPageKind, entries: readonly PostSearchV5PackedPageEntry[]): Promise<PostSearchV5WrittenPackedPage>;
/** Read one raw block by CID, verify its SHA-256 identity, then decode it strictly. */
export declare function readPostSearchV5PackedPage(store: Store, root: CID): Promise<PostSearchV5PackedPage>;
//# sourceMappingURL=postSearchV5PackedPage.d.ts.map