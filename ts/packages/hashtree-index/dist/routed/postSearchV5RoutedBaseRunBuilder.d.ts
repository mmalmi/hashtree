import type { Store } from '@hashtree/core';
import type { RankedSearchBuildOptions, RankedSearchDocument } from '../ranked-types.js';
import { type PostSearchV5RoutedRunLookup } from './postSearchV5RoutedRun.js';
export interface PostSearchV5RoutedBaseRunBuildOptions {
    maxDocuments?: number;
    maxTokenOccurrences?: number;
    maxReachableNodeCount?: number;
    fields?: RankedSearchBuildOptions['fields'];
    maxTokensPerField?: number;
    documentTargetPageBytes?: number;
    postingTargetPageBytes?: number;
    termTargetPageBytes?: number;
    /** Skip full post-write re-read verification when building trusted local runs. */
    skipDeepVerify?: boolean;
}
/**
 * Build one bounded level-0 routed run. Documents are retained only for this
 * source batch; the writer persists canonical packed pages rather than one
 * durable block per event.
 */
export declare function buildPostSearchV5RoutedBaseRun(store: Store, input: Iterable<RankedSearchDocument>, options?: PostSearchV5RoutedBaseRunBuildOptions): Promise<PostSearchV5RoutedRunLookup>;
//# sourceMappingURL=postSearchV5RoutedBaseRunBuilder.d.ts.map