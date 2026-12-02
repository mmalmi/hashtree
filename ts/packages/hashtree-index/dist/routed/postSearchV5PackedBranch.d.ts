import type { Store } from '@hashtree/core';
import { type PostSearchV5PackedPageKind } from './postSearchV5PackedPage.js';
import { type PostSearchV5PageRouterSummary } from './postSearchV5PageRouter.js';
export interface PostSearchV5PackedBranchSummary extends PostSearchV5PageRouterSummary {
    entryCount: number;
}
export interface PostSearchV5PackedBranchWriter {
    append(key: string, value: string): Promise<void>;
    finish(): Promise<PostSearchV5PackedBranchSummary | null>;
}
export declare function createPostSearchV5PackedBranchWriter(store: Store, pageKind: PostSearchV5PackedPageKind, options?: {
    targetPageBytes?: number;
}): PostSearchV5PackedBranchWriter;
//# sourceMappingURL=postSearchV5PackedBranch.d.ts.map