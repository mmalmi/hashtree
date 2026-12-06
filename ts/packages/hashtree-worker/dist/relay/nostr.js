// @ts-nocheck
/**
 * Nostr Relay Manager for Worker
 *
 * Manages WebSocket connections to Nostr relays using nostr-pubsub's native RelayPool.
 * Provides subscribe/publish functionality for the worker.
 *
 * Used for:
 * - Tree root resolution (kind 30064, with legacy 30078 support)
 */
import { normalizeRelayUrlKey, RelayPool } from 'nostr-pubsub/pool';
export class NostrManager {
    pool;
    relays = [];
    subscriptions = new Map();
    relayStats = new Map();
    onEvent = null;
    onEose = null;
    constructor() {
        this.pool = new RelayPool();
    }
    /**
     * Initialize with relay URLs
     */
    init(relays) {
        this.relays = relays;
        // Initialize stats for each relay
        for (const url of relays) {
            let normalizedUrl = url;
            try {
                normalizedUrl = normalizeRelayUrlKey(url);
            }
            catch { /* keep raw */ }
            this.relayStats.set(url, {
                url,
                normalizedUrl,
                connected: false,
                eventsReceived: 0,
                eventsSent: 0,
            });
        }
    }
    /**
     * Set event callback
     */
    setOnEvent(callback) {
        this.onEvent = callback;
    }
    /**
     * Set EOSE callback
     */
    setOnEose(callback) {
        this.onEose = callback;
    }
    /**
     * Subscribe to events matching filters (sent together in a single REQ per relay)
     */
    subscribe(subId, filters) {
        // Close existing subscription with same ID if any
        this.unsubscribe(subId);
        const poolFilters = filters.map((f) => {
            const poolFilter = {
                ...(f.ids !== undefined ? { ids: f.ids } : {}),
                ...(f.authors !== undefined ? { authors: f.authors } : {}),
                ...(f.kinds !== undefined ? { kinds: f.kinds } : {}),
                ...(f.since !== undefined ? { since: f.since } : {}),
                ...(f.until !== undefined ? { until: f.until } : {}),
                ...(f.limit !== undefined ? { limit: f.limit } : {}),
            };
            for (const key of Object.keys(f)) {
                if (key.startsWith('#') && f[key]) {
                    poolFilter[key] = f[key];
                }
            }
            return poolFilter;
        });
        if (poolFilters.length === 0)
            return;
        try {
            const sub = this.pool.subscribe(this.relays, poolFilters, {
                receivedEvent: (relay) => {
                    for (const stats of this.relayStats.values()) {
                        if (stats.normalizedUrl === relay.url) {
                            stats.connected = true;
                            stats.eventsReceived++;
                            break;
                        }
                    }
                },
                onevent: (event) => {
                    const signedEvent = {
                        id: event.id,
                        pubkey: event.pubkey,
                        kind: event.kind,
                        content: event.content,
                        tags: event.tags,
                        created_at: event.created_at,
                        sig: event.sig,
                    };
                    this.onEvent?.(subId, signedEvent);
                },
                oneose: () => {
                    this.onEose?.(subId);
                },
            });
            this.subscriptions.set(subId, { id: subId, filters, sub });
        }
        catch (err) {
            console.error('[NostrManager] Error creating subscription:', subId, err);
        }
    }
    /**
     * Unsubscribe from a subscription
     */
    unsubscribe(subId) {
        const entry = this.subscriptions.get(subId);
        if (entry) {
            entry.sub.close();
            this.subscriptions.delete(subId);
        }
    }
    /**
     * Publish an event to all relays
     */
    async publish(event) {
        const poolEvent = {
            id: event.id,
            pubkey: event.pubkey,
            kind: event.kind,
            content: event.content,
            tags: event.tags,
            created_at: event.created_at,
            sig: event.sig,
        };
        try {
            await Promise.any(this.pool.publish(this.relays, poolEvent));
            for (const [, stats] of this.relayStats) {
                stats.eventsSent++;
            }
        }
        catch (err) {
            console.error('[NostrManager] Failed to publish:', err);
            throw err;
        }
    }
    /**
     * Get relay connection stats
     */
    getRelayStats() {
        const statuses = this.pool.listConnectionStatus();
        const result = [];
        for (const [, stats] of this.relayStats) {
            const liveConnected = statuses.get(stats.normalizedUrl);
            result.push({
                url: stats.url,
                connected: liveConnected ?? stats.connected,
                eventsReceived: stats.eventsReceived,
                eventsSent: stats.eventsSent,
            });
        }
        return result;
    }
    /**
     * Update relay connection status
     * Called when connection state changes
     */
    setRelayConnected(url, connected) {
        const stats = this.relayStats.get(url);
        if (stats) {
            stats.connected = connected;
        }
    }
    /**
     * Close all subscriptions and connections
     */
    close() {
        for (const entry of this.subscriptions.values()) {
            entry.sub.close();
        }
        this.subscriptions.clear();
        this.pool.destroy();
    }
}
// Singleton instance for the worker
let instance = null;
export function getNostrManager() {
    if (!instance) {
        instance = new NostrManager();
    }
    return instance;
}
export function closeNostrManager() {
    if (instance) {
        instance.close();
        instance = null;
    }
}
//# sourceMappingURL=nostr.js.map