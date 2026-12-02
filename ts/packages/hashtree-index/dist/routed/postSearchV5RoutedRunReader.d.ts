import { type CID, type Store } from '@hashtree/core';
import { type PostSearchV5RoutedRunLookup, type PostSearchV5RoutedRunReadOptions } from './postSearchV5RoutedRunTypes.js';
export declare function openPostSearchV5RoutedRun(store: Store, root: CID): Promise<PostSearchV5RoutedRunLookup>;
/** Full bounded structural verification; no corpus-sized arrays or maps are retained. */
export declare function readPostSearchV5RoutedRun(store: Store, root: CID, options?: PostSearchV5RoutedRunReadOptions): Promise<PostSearchV5RoutedRunLookup>;
//# sourceMappingURL=postSearchV5RoutedRunReader.d.ts.map