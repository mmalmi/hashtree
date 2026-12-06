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

import { normalizeRelayUrlKey, RelayPool, type SubCloser } from 'nostr-pubsub/pool';
import type { Filter } from 'nostr-tools/filter';
import type { Event } from 'nostr-tools/pure';
import type { NostrFilter, SignedEvent, RelayStats } from './protocol';

// Subscription entry
interface Subscription {
  id: string;
  filters: NostrFilter[];
  sub: SubCloser;
}

// Relay connection stats
interface RelayStatsInternal {
  url: string;
  normalizedUrl: string;
  connected: boolean;
  eventsReceived: number;
  eventsSent: number;
}

export class NostrManager {
  private pool: RelayPool;
  private relays: string[] = [];
  private subscriptions = new Map<string, Subscription>();
  private relayStats = new Map<string, RelayStatsInternal>();
  private onEvent: ((subId: string, event: SignedEvent) => void) | null = null;
  private onEose: ((subId: string) => void) | null = null;

  constructor() {
    this.pool = new RelayPool();
  }

  /**
   * Initialize with relay URLs
   */
  init(relays: string[]): void {
    this.relays = relays;

    // Initialize stats for each relay
    for (const url of relays) {
      let normalizedUrl = url;
      try { normalizedUrl = normalizeRelayUrlKey(url); } catch { /* keep raw */ }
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
  setOnEvent(callback: (subId: string, event: SignedEvent) => void): void {
    this.onEvent = callback;
  }

  /**
   * Set EOSE callback
   */
  setOnEose(callback: (subId: string) => void): void {
    this.onEose = callback;
  }

  /**
   * Subscribe to events matching filters (sent together in a single REQ per relay)
   */
  subscribe(subId: string, filters: NostrFilter[]): void {
    // Close existing subscription with same ID if any
    this.unsubscribe(subId);

    const poolFilters: Filter[] = filters.map((f) => {
      const poolFilter: Filter = {
        ...(f.ids !== undefined ? { ids: f.ids } : {}),
        ...(f.authors !== undefined ? { authors: f.authors } : {}),
        ...(f.kinds !== undefined ? { kinds: f.kinds } : {}),
        ...(f.since !== undefined ? { since: f.since } : {}),
        ...(f.until !== undefined ? { until: f.until } : {}),
        ...(f.limit !== undefined ? { limit: f.limit } : {}),
      };
      for (const key of Object.keys(f)) {
        if (key.startsWith('#') && f[key]) {
          (poolFilter as Record<string, unknown>)[key] = f[key];
        }
      }
      return poolFilter;
    });

    if (poolFilters.length === 0) return;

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
        onevent: (event: Event) => {
          const signedEvent: SignedEvent = {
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
    } catch (err) {
      console.error('[NostrManager] Error creating subscription:', subId, err);
    }
  }

  /**
   * Unsubscribe from a subscription
   */
  unsubscribe(subId: string): void {
    const entry = this.subscriptions.get(subId);
    if (entry) {
      entry.sub.close();
      this.subscriptions.delete(subId);
    }
  }

  /**
   * Publish an event to all relays
   */
  async publish(event: SignedEvent): Promise<void> {
    const poolEvent: Event = {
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
    } catch (err) {
      console.error('[NostrManager] Failed to publish:', err);
      throw err;
    }
  }

  /**
   * Get relay connection stats
   */
  getRelayStats(): RelayStats[] {
    const statuses = this.pool.listConnectionStatus();
    const result: RelayStats[] = [];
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
  setRelayConnected(url: string, connected: boolean): void {
    const stats = this.relayStats.get(url);
    if (stats) {
      stats.connected = connected;
    }
  }

  /**
   * Close all subscriptions and connections
   */
  close(): void {
    for (const entry of this.subscriptions.values()) {
      entry.sub.close();
    }
    this.subscriptions.clear();
    this.pool.destroy();
  }
}

// Singleton instance for the worker
let instance: NostrManager | null = null;

export function getNostrManager(): NostrManager {
  if (!instance) {
    instance = new NostrManager();
  }
  return instance;
}

export function closeNostrManager(): void {
  if (instance) {
    instance.close();
    instance = null;
  }
}
