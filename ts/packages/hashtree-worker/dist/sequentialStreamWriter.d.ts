export interface SequentialStreamWriter {
    enqueue(chunk: Uint8Array): void;
    close(): void;
    abort(reason?: unknown): void;
    dispose(): void;
}
export interface StreamWriterLike {
    write(chunk: Uint8Array): Promise<unknown>;
    close(): Promise<unknown>;
    abort(reason?: unknown): Promise<unknown>;
    closed?: Promise<unknown>;
}
export interface SequentialStreamWriterOptions {
    writer: StreamWriterLike;
    inactivityTimeoutMs?: number;
    timeoutMessage?: string;
    onTimeout?: (error: Error) => void;
    onError?: (error: unknown) => void;
    onClosed?: () => void;
    setTimeoutFn?: typeof setTimeout;
    clearTimeoutFn?: typeof clearTimeout;
}
export declare function createSequentialStreamWriter(options: SequentialStreamWriterOptions): SequentialStreamWriter;
//# sourceMappingURL=sequentialStreamWriter.d.ts.map