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
import { BLOSSOM_SERVER_LIST_KIND, isNewerReplaceableEvent, mergeBlossomServersWithAuthorReadServers, mergeBlossomServersWithOwnServers, parseAuthorBlossomServerListEvent, } from '@hashtree/nostr';
const AUTHOR_BLOSSOM_CACHE_MAX_ENTRIES = 64;
export class AuthorBlossomServerTracker {
    enabled = true;
    discoverOwnServers = true;
    ownPubkey = null;
    isAuthorTrusted = null;
    allowLoopbackHttp = false;
    configuredServers = [];
    activeAuthors = new Set();
    cache = new Map();
    lastEffectiveHash = '';
    configure(config) {
        this.enabled = config.enabled !== false;
        this.discoverOwnServers = config.discoverOwnServers !== false;
        this.ownPubkey = config.ownPubkey ? config.ownPubkey.trim().toLowerCase() || null : null;
        this.isAuthorTrusted = config.isAuthorTrusted ?? null;
        this.allowLoopbackHttp = config.allowLoopbackHttp === true;
        this.configuredServers = (config.configuredServers ?? []).map(server => ({ ...server }));
        return this.computeUpdate();
    }
    isEnabled() {
        return this.enabled;
    }
    isOwnDiscoveryEnabled() {
        return this.discoverOwnServers;
    }
    allowsLoopbackHttp() {
        return this.allowLoopbackHttp;
    }
    setOwnPubkey(pubkeyHex) {
        const normalized = pubkeyHex ? pubkeyHex.trim().toLowerCase() || null : null;
        if (normalized === this.ownPubkey)
            return this.unchanged();
        this.ownPubkey = normalized;
        return this.computeUpdate();
    }
    setDiscoverOwnServers(enabled) {
        if (this.discoverOwnServers === enabled)
            return this.unchanged();
        this.discoverOwnServers = enabled;
        return this.computeUpdate();
    }
    setAuthorTrustFilter(isAuthorTrusted) {
        this.isAuthorTrusted = isAuthorTrusted ?? null;
        return this.computeUpdate();
    }
    refresh() {
        return this.computeUpdate();
    }
    setConfiguredServers(servers) {
        this.configuredServers = servers.map(server => ({ ...server }));
        return this.computeUpdate();
    }
    activateAuthor(pubkeyHex) {
        const normalized = pubkeyHex.trim().toLowerCase();
        if (!normalized)
            return this.unchanged();
        this.activeAuthors.add(normalized);
        return this.computeUpdate();
    }
    deactivateAuthor(pubkeyHex) {
        const normalized = pubkeyHex.trim().toLowerCase();
        if (!normalized || !this.activeAuthors.delete(normalized)) {
            return this.unchanged();
        }
        return this.computeUpdate();
    }
    handleEvent(event) {
        if (event.kind !== BLOSSOM_SERVER_LIST_KIND || typeof event.pubkey !== 'string') {
            return this.unchanged();
        }
        const pubkey = event.pubkey.trim().toLowerCase();
        if (!pubkey)
            return this.unchanged();
        const isOwnEvent = this.discoverOwnServers && this.ownPubkey !== null && pubkey === this.ownPubkey;
        if (!this.enabled && !isOwnEvent) {
            return this.unchanged();
        }
        const existing = this.cache.get(pubkey);
        if (!isNewerReplaceableEvent(event, existing)) {
            return this.unchanged();
        }
        const urls = parseAuthorBlossomServerListEvent(event, {
            expectedPubkey: pubkey,
            allowLoopbackHttp: this.allowLoopbackHttp,
        });
        if (urls === null)
            return this.unchanged();
        // Refresh LRU order and enforce bound (keeping own pubkey from evicting itself).
        if (this.cache.has(pubkey)) {
            this.cache.delete(pubkey);
        }
        else if (this.cache.size >= AUTHOR_BLOSSOM_CACHE_MAX_ENTRIES) {
            for (const candidate of this.cache.keys()) {
                if (candidate !== this.ownPubkey) {
                    this.cache.delete(candidate);
                    break;
                }
            }
        }
        this.cache.set(pubkey, {
            createdAt: event.created_at ?? 0,
            id: event.id ?? '',
            urls,
        });
        if (!isOwnEvent && !this.activeAuthors.has(pubkey)) {
            return this.unchanged();
        }
        return this.computeUpdate();
    }
    getCachedServers(pubkeyHex) {
        return [...(this.cache.get(pubkeyHex.trim().toLowerCase())?.urls ?? [])];
    }
    getOwnServers() {
        if (!this.discoverOwnServers || !this.ownPubkey)
            return [];
        return this.getCachedServers(this.ownPubkey);
    }
    getCachedOwnServers() {
        if (!this.ownPubkey)
            return [];
        return this.getCachedServers(this.ownPubkey);
    }
    getEffectiveServers() {
        let base = this.configuredServers.map(server => ({ ...server }));
        if (this.discoverOwnServers && this.ownPubkey) {
            const ownUrls = this.cache.get(this.ownPubkey)?.urls ?? [];
            if (ownUrls.length > 0) {
                base = mergeBlossomServersWithOwnServers(base, ownUrls);
            }
        }
        if (!this.enabled || this.activeAuthors.size === 0) {
            return base;
        }
        const activeAuthorUrls = [];
        const seen = new Set();
        for (const pubkey of this.activeAuthors) {
            if (pubkey === this.ownPubkey)
                continue;
            if (this.isAuthorTrusted && !this.isAuthorTrusted(pubkey))
                continue;
            const entry = this.cache.get(pubkey);
            if (!entry)
                continue;
            for (const url of entry.urls) {
                if (seen.has(url))
                    continue;
                seen.add(url);
                activeAuthorUrls.push(url);
            }
        }
        return mergeBlossomServersWithAuthorReadServers(base, activeAuthorUrls);
    }
    reset() {
        this.enabled = true;
        this.discoverOwnServers = true;
        this.ownPubkey = null;
        this.isAuthorTrusted = null;
        this.allowLoopbackHttp = false;
        this.configuredServers = [];
        this.activeAuthors.clear();
        this.cache.clear();
        this.lastEffectiveHash = '';
    }
    unchanged() {
        return { changed: false, effectiveServers: this.getEffectiveServers() };
    }
    computeUpdate() {
        const effectiveServers = this.getEffectiveServers();
        const nextHash = JSON.stringify(effectiveServers);
        const changed = nextHash !== this.lastEffectiveHash;
        this.lastEffectiveHash = nextHash;
        return { changed, effectiveServers };
    }
}
//# sourceMappingURL=authorBlossomServers.js.map