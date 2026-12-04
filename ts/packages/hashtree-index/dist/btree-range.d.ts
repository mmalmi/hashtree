import { LinkType, type CID, type HashTree, type TreeEntry } from '@hashtree/core';
export interface BTreeRangeOptions {
    /**
     * Max concurrent directory node fetches when scanning across multiple leaves.
     * Starts at 1 while locating leaf 0 so narrow/point reads do zero speculative
     * work, then ramps up to `maxParallel` once the consumer moves past leaf 0.
     * Default: 1 (serial traversal).
     */
    maxParallel?: number;
    /** Optional abort signal cancelling directory traversal and speculative prefetches. */
    signal?: AbortSignal;
}
export interface BTreeRangeScanContext {
    tree: HashTree;
    listDirectory?: (node: CID, signal?: AbortSignal) => Promise<TreeEntry[]>;
    entryType: LinkType;
    isLeafNode: (entries: TreeEntry[]) => boolean;
    sortEntries: (entries: TreeEntry[]) => TreeEntry[];
    unescapeKey: (name: string) => string;
    compareKeys: (left: string, right: string) => number;
    rangeFirstEntryIndex: (sorted: TreeEntry[], start: string) => number;
    rangeFirstChildIndex: (sorted: TreeEntry[], start: string) => number;
}
export declare function streamBTreeRangeEntries(ctx: BTreeRangeScanContext, root: CID, start: string | undefined, end: string | undefined, options?: BTreeRangeOptions): AsyncGenerator<[string, TreeEntry]>;
//# sourceMappingURL=btree-range.d.ts.map