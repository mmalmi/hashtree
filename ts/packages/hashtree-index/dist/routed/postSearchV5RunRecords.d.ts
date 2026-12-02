import type { RankedSearchDocument, RankedTermStats } from '../ranked-types.js';
import { type PostSearchV5Posting, type PostSearchV5RecordManifest, type PostSearchV5StoredDocument, type PostSearchV5TermStats } from './postSearchV5RunTypes.js';
/** Exact token/position projection shared by fixed and routed v5 run builders. */
export declare function tokenizePostSearchV5Field(value: RankedSearchDocument['fields'][string], maximum: number): {
    length: number;
    occurrences: Array<{
        term: string;
        position: number;
    }>;
};
export declare function parsePostSearchV5StoredDocument(id: string, raw: string, manifest: PostSearchV5RecordManifest): PostSearchV5StoredDocument;
export declare function parsePostSearchV5Posting(raw: unknown, label: string, manifest: PostSearchV5RecordManifest, documents?: ReadonlyMap<string, PostSearchV5StoredDocument>): PostSearchV5Posting;
export declare function parsePostSearchV5TermStats(raw: string, term: string, manifest: PostSearchV5RecordManifest): PostSearchV5TermStats;
export declare function postSearchV5TermStatistics(postings: readonly PostSearchV5Posting[]): RankedTermStats;
export declare function postSearchV5PostingTerm(key: string): string;
export declare function parsePostSearchV5PostingKey(key: string): {
    term: string;
    part: number;
};
//# sourceMappingURL=postSearchV5RunRecords.d.ts.map