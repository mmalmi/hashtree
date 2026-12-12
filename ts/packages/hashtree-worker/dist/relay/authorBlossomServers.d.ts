/**
 * Scoped BUD-03 (kind 10063) author Blossom server tracking for the relay worker.
 *
 * Author-advertised servers are:
 * - always read-only (`read: true, write: false`)
 * - strictly sanitized (public HTTPS by default; loopback HTTP only when opted in for local tests)
 * - scoped to currently subscribed/active tree authors so servers are dropped on unsubscribe
 * - never overriding or mutating the viewer's own configured Blossom servers
 */
import type { BlossomServerConfig, SignedEvent } from './protocol';
export interface AuthorBlossomTrackerConfig {
    enabled?: boolean;
    allowLoopbackHttp?: boolean;
    configuredServers?: readonly BlossomServerConfig[];
}
export interface AuthorBlossomUpdateResult {
    changed: boolean;
    effectiveServers: BlossomServerConfig[];
}
export declare class AuthorBlossomServerTracker {
    private enabled;
    private allowLoopbackHttp;
    private configuredServers;
    private readonly activeAuthors;
    private readonly cache;
    private lastEffectiveHash;
    configure(config: AuthorBlossomTrackerConfig): AuthorBlossomUpdateResult;
    isEnabled(): boolean;
    allowsLoopbackHttp(): boolean;
    setConfiguredServers(servers: readonly BlossomServerConfig[]): AuthorBlossomUpdateResult;
    activateAuthor(pubkeyHex: string): AuthorBlossomUpdateResult;
    deactivateAuthor(pubkeyHex: string): AuthorBlossomUpdateResult;
    handleEvent(event: SignedEvent): AuthorBlossomUpdateResult;
    getCachedServers(pubkeyHex: string): string[];
    getEffectiveServers(): BlossomServerConfig[];
    reset(): void;
    private unchanged;
    private computeUpdate;
}
//# sourceMappingURL=authorBlossomServers.d.ts.map