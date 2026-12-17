/**
 * Scoped BUD-03 (kind 10063) Blossom server tracking for the relay worker.
 *
 * - Own user's kind 10063 servers (when `discoverOwnServers !== false`):
 *   - sanitized (public HTTPS by default; loopback HTTP only when opted in for local tests)
 *   - merged as read+write (`read: true, write: true`) alongside configured servers so writes
 *     fan out to both local defaults and the signed-in user's published Blossom servers
 * - Subscribed remote authors' kind 10063 servers (when `enabled !== false`):
 *   - always read-only (`read: true, write: false`)
 *   - strictly sanitized and scoped to currently subscribed/active tree authors
 *   - optionally gated by an `isAuthorTrusted` predicate (e.g. social graph follow distance)
 *   - never overriding or mutating the viewer's own configured Blossom servers
 */
import type { BlossomServerConfig, SignedEvent } from './protocol';
export interface AuthorBlossomTrackerConfig {
    enabled?: boolean;
    /** Discover write+read Blossom servers from the signed-in user's own BUD-03 (kind 10063) list. Defaults to true. */
    discoverOwnServers?: boolean;
    /** Hex pubkey of the signed-in user for own BUD-03 write-server discovery. */
    ownPubkey?: string | null;
    /** Optional trust check for remote author BUD-03 read-server discovery. */
    isAuthorTrusted?: (pubkeyHex: string) => boolean;
    allowLoopbackHttp?: boolean;
    configuredServers?: readonly BlossomServerConfig[];
}
export interface AuthorBlossomUpdateResult {
    changed: boolean;
    effectiveServers: BlossomServerConfig[];
}
export declare class AuthorBlossomServerTracker {
    private enabled;
    private discoverOwnServers;
    private ownPubkey;
    private isAuthorTrusted;
    private allowLoopbackHttp;
    private configuredServers;
    private readonly activeAuthors;
    private readonly cache;
    private lastEffectiveHash;
    configure(config: AuthorBlossomTrackerConfig): AuthorBlossomUpdateResult;
    isEnabled(): boolean;
    isOwnDiscoveryEnabled(): boolean;
    allowsLoopbackHttp(): boolean;
    setOwnPubkey(pubkeyHex: string | null): AuthorBlossomUpdateResult;
    setDiscoverOwnServers(enabled: boolean): AuthorBlossomUpdateResult;
    setAuthorTrustFilter(isAuthorTrusted?: (pubkeyHex: string) => boolean): AuthorBlossomUpdateResult;
    refresh(): AuthorBlossomUpdateResult;
    setConfiguredServers(servers: readonly BlossomServerConfig[]): AuthorBlossomUpdateResult;
    activateAuthor(pubkeyHex: string): AuthorBlossomUpdateResult;
    deactivateAuthor(pubkeyHex: string): AuthorBlossomUpdateResult;
    handleEvent(event: SignedEvent): AuthorBlossomUpdateResult;
    getCachedServers(pubkeyHex: string): string[];
    getOwnServers(): string[];
    getCachedOwnServers(): string[];
    getEffectiveServers(): BlossomServerConfig[];
    reset(): void;
    private unchanged;
    private computeUpdate;
}
//# sourceMappingURL=authorBlossomServers.d.ts.map