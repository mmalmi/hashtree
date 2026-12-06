export interface WorkerPortRegistry<T> {
    byClientId: Map<string, T>;
    byClientKey: Map<string, T>;
    defaultPort: T | null;
}
export declare function lookupWorkerPort<T>(registry: WorkerPortRegistry<T>, clientId?: string | null, clientKey?: string | null): T | null;
export declare function waitForWorkerPort<T>(lookup: () => T | null, options?: {
    timeoutMs?: number;
    intervalMs?: number;
    subscribe?: (onUpdate: () => void) => () => void;
}): Promise<T | null>;
//# sourceMappingURL=swWorkerPort.d.ts.map