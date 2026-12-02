import { type CID, type Link, type TreeEntry } from '@hashtree/core';
import type { RankedSearchFieldManifest } from '../ranked-types.js';
import type { PostSearchV5PackedBranchSummary } from './postSearchV5PackedBranch.js';
import { type PostSearchV5RoutedBranchManifest, type PostSearchV5RoutedRunExpected, type PostSearchV5RoutedRunManifest } from './postSearchV5RoutedRunTypes.js';
export declare function parsePostSearchV5RoutedRunManifest(bytes: Uint8Array): PostSearchV5RoutedRunManifest;
export declare function validatePostSearchV5RoutedFields(input: readonly RankedSearchFieldManifest[], documentCount: number): RankedSearchFieldManifest[];
export declare function postSearchV5RoutedBranchManifest(summary: PostSearchV5PackedBranchSummary): PostSearchV5RoutedBranchManifest;
export declare function postSearchV5RoutedBranchEntry(name: string, summary: PostSearchV5PackedBranchSummary): TreeEntry;
export declare function bindPostSearchV5RoutedBranchLink(links: readonly Link[], name: string, branch: PostSearchV5RoutedBranchManifest): CID;
export declare function assertPostSearchV5RoutedExpected(manifest: PostSearchV5RoutedRunManifest, expected: PostSearchV5RoutedRunExpected): void;
export declare function encodePostSearchV5RoutedRunManifest(manifest: PostSearchV5RoutedRunManifest): Uint8Array;
//# sourceMappingURL=postSearchV5RoutedRunManifest.d.ts.map