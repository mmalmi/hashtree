import { type PostSearchV5Posting, type PostSearchV5RecordManifest, type PostSearchV5StoredDocument, type PostSearchV5TermStats } from './postSearchV5Run.js';
import { type PostSearchV5CurrentTermBuild, type PostSearchV5RoutedRunManifest } from './postSearchV5RoutedRunTypes.js';
export declare function postSearchV5PostingKey(term: string, part: number): string;
export declare function postSearchV5RoutedPostingTerm(value: unknown): string;
export declare function parsePostSearchV5RoutedPostingKey(key: string): {
    term: string;
    part: number;
};
export declare function normalizePostSearchV5RoutedDocument(id: string, input: PostSearchV5StoredDocument): {
    document: PostSearchV5StoredDocument;
    raw: string;
};
export declare function normalizePostSearchV5RoutedPosting(input: PostSearchV5Posting, label: string): {
    posting: PostSearchV5Posting;
};
export declare function normalizePostSearchV5RoutedTermStats(input: PostSearchV5TermStats): PostSearchV5TermStats;
export declare function postSearchV5RoutedTermStats(current: PostSearchV5CurrentTermBuild): PostSearchV5TermStats;
export declare function parsePostSearchV5RoutedPostingPart(raw: string, key: string, manifest: PostSearchV5RoutedRunManifest): PostSearchV5Posting[];
export declare function encodePostSearchV5RoutedDocument(document: PostSearchV5StoredDocument, manifest: PostSearchV5RecordManifest): string;
export declare function encodePostSearchV5RoutedTermStats(stats: PostSearchV5TermStats): string;
//# sourceMappingURL=postSearchV5RoutedRunRecords.d.ts.map