import type { PostSearchV5PackedPageEntry } from './postSearchV5PackedPage.js';
import { type PostSearchV5PageRouter } from './postSearchV5PageRouter.js';
import type { PostSearchV5RoutedRunEnvelope, PostSearchV5RoutedRunLookup } from './postSearchV5RoutedRunTypes.js';
import type { Store } from '@hashtree/core';
export declare function openPostSearchV5RoutedEnvelope(store: Store, envelope: PostSearchV5RoutedRunEnvelope): Promise<PostSearchV5RoutedRunLookup>;
export declare function streamPostSearchV5RoutedBranchEntries(router: PostSearchV5PageRouter): AsyncGenerator<PostSearchV5PackedPageEntry>;
//# sourceMappingURL=postSearchV5RoutedRunLookup.d.ts.map