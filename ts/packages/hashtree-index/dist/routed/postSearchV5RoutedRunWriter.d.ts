import { type Store } from '@hashtree/core';
import { type PostSearchV5RoutedRunWriter } from './postSearchV5RoutedRunTypes.js';
export interface PostSearchV5RoutedRunWriterOptions {
    documentTargetPageBytes?: number;
    postingTargetPageBytes?: number;
    termTargetPageBytes?: number;
}
export declare function createPostSearchV5RoutedRunWriter(store: Store, options?: PostSearchV5RoutedRunWriterOptions): PostSearchV5RoutedRunWriter;
//# sourceMappingURL=postSearchV5RoutedRunWriter.d.ts.map