import { HashTree, LinkType, type CID, type Store, type TreeEntry } from '@hashtree/core';
import { type PostSearchV5PackedPageEntry, type PostSearchV5PackedPageKind } from './postSearchV5PackedPage.js';
export interface PostSearchV5BranchBuild {
    root: CID;
    pageCount: number;
    entryCount: number;
}
export interface PostSearchV5BucketEntry {
    bucketKey: string;
    key: string;
    value: string;
}
export interface PostSearchV5ReadBranch {
    entries: PostSearchV5PackedPageEntry[];
    pageCount: number;
}
export declare function buildPostSearchV5Branch(store: Store, tree: HashTree, kind: PostSearchV5PackedPageKind, entries: readonly PostSearchV5BucketEntry[]): Promise<PostSearchV5BranchBuild>;
export declare function readPostSearchV5Branch(tree: HashTree, store: Store, root: CID, kind: PostSearchV5PackedPageKind): Promise<PostSearchV5ReadBranch>;
export declare function readPostSearchV5BucketEntries(tree: HashTree, store: Store, branchRoot: CID, kind: PostSearchV5PackedPageKind, logicalKey: string): Promise<PostSearchV5PackedPageEntry[]>;
export declare function readPostSearchV5RawBlock(store: Store, cid: CID, label: string): Promise<Uint8Array>;
export declare function postSearchV5ReachableHashes(tree: HashTree, roots: readonly CID[]): Promise<Set<string>>;
export declare function postSearchV5RequiredEntry(entries: readonly TreeEntry[], name: string, type: LinkType): TreeEntry;
export declare function assertPostSearchV5ExactNames(entries: readonly TreeEntry[], expected: readonly string[], label: string): void;
export declare function postSearchV5DirectoryEntry(name: string, cid: CID): TreeEntry;
export declare function postSearchV5BlobEntry(name: string, cid: CID, size: number): TreeEntry;
export declare function postSearchV5PageName(index: number): string;
//# sourceMappingURL=postSearchV5RunStorage.d.ts.map