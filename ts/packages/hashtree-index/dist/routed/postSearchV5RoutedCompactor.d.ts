import type { CID, Store } from '@hashtree/core';
import { type PostSearchV5RoutedRunLookup } from './postSearchV5RoutedRun.js';
export interface PostSearchV5RoutedCompactionOptions {
    maxDocumentCount?: number;
    maxTermCount?: number;
    maxPostingCount?: number;
    maxPostingPartCount?: number;
    maxStoredValueCount?: number;
    maxTokenOccurrenceCount?: number;
    maxInputReachableNodeCount?: number;
    maxOutputReachableNodeCount?: number;
    documentTargetPageBytes?: number;
    postingTargetPageBytes?: number;
    termTargetPageBytes?: number;
    /**
     * Trust already-verified locally built runs without re-scanning every input
     * and output block during intermediate compactions. Counters and ordering
     * invariants are still enforced during the merge pass.
     */
    skipDeepVerify?: boolean;
}
/**
 * Strictly verifies and merges two disjoint routed runs without retaining either corpus.
 * The returned lookup has itself passed the complete routed-run verifier.
 */
export declare function compactPostSearchV5RoutedRuns(store: Store, leftRoot: CID, rightRoot: CID, options?: PostSearchV5RoutedCompactionOptions): Promise<PostSearchV5RoutedRunLookup>;
//# sourceMappingURL=postSearchV5RoutedCompactor.d.ts.map