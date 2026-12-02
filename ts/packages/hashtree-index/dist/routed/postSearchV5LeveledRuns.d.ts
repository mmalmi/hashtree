export declare const POST_SEARCH_V5_LEVELED_RUN_STATE_FORMAT: "iris-social/post-search-v5-leveled-runs@1";
export interface PostSearchV5LeveledRun {
    id: string;
    level: number;
    oldestBatch: number;
    newestBatchExclusive: number;
    root: string;
    documentCount: number;
    compactedFromRoots: [string, string] | null;
}
export interface PostSearchV5CompactionTask {
    id: string;
    outputLevel: number;
    oldestBatch: number;
    newestBatchExclusive: number;
    inputRunIds: [string, string];
    inputRoots: [string, string];
    documentCount: number;
}
export interface PostSearchV5LeveledRunState {
    format: typeof POST_SEARCH_V5_LEVELED_RUN_STATE_FORMAT;
    batchSize: number;
    nextBatch: number;
    runs: PostSearchV5LeveledRun[];
    tasks: PostSearchV5CompactionTask[];
}
export interface PostSearchV5BatchRunInput {
    batch: number;
    root: string;
    documentCount: number;
}
export interface PostSearchV5CompactionCompletion {
    task: PostSearchV5CompactionTask;
    outputRoot: string;
}
export interface PostSearchV5CompactionTransition {
    state: PostSearchV5LeveledRunState;
    replayed: boolean;
}
export interface PostSearchV5RunCatalog {
    batchSize: number;
    batchCount: number;
    documentCount: number;
    /** Query order. A newer ingestion range always precedes an older one. */
    runsNewestFirst: PostSearchV5LeveledRun[];
}
export interface PostSearchV5PublicationPlan {
    /** False means finish a level-0 carry before admitting another source batch. */
    canAppendBatch: boolean;
    /** Every active level has at most the two immutable inputs of one carry. */
    publishable: boolean;
    /** Tasks whose output will not create a third run at its destination level. */
    runnableTasks: PostSearchV5CompactionTask[];
}
export declare const POST_SEARCH_V5_MAX_PUBLISHED_RUNS_PER_LEVEL = 2;
export declare function createPostSearchV5LeveledRunState(batchSize?: number): PostSearchV5LeveledRunState;
/** Add exactly the next durable source batch and expose every independent carry task. */
export declare function appendPostSearchV5BatchRun(rawState: unknown, input: PostSearchV5BatchRunInput): PostSearchV5LeveledRunState;
/**
 * Atomically replace the task's two immutable input runs with its output.
 * Replaying the just-persisted completion is idempotent while that output run
 * remains active; any stale or root-mismatched completion fails closed.
 */
export declare function completePostSearchV5Compaction(rawState: unknown, completion: PostSearchV5CompactionCompletion): PostSearchV5CompactionTransition;
/** Validate and clone a persisted state, rejecting non-canonical ordering or metadata. */
export declare function parsePostSearchV5LeveledRunState(value: unknown): PostSearchV5LeveledRunState;
export declare function isPostSearchV5LeveledRunState(value: unknown): value is PostSearchV5LeveledRunState;
/** Canonical JSON is useful for atomic restart checkpoints and byte-level identity checks. */
export declare function encodePostSearchV5LeveledRunState(rawState: unknown): string;
export declare function decodePostSearchV5LeveledRunState(serialized: string): PostSearchV5LeveledRunState;
export declare function postSearchV5RunCatalog(rawState: unknown): PostSearchV5RunCatalog;
/**
 * Apply LSM backpressure without blocking a fresh tail on an unrelated large
 * carry. Two inputs may remain published while their replacement builds.
 */
export declare function planPostSearchV5Publication(rawState: unknown): PostSearchV5PublicationPlan;
//# sourceMappingURL=postSearchV5LeveledRuns.d.ts.map