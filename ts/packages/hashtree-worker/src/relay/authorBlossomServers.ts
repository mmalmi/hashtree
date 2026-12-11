/**
 * Scoped BUD-03 (kind 10063) author Blossom server tracking for the relay worker.
 *
 * Author-advertised servers are:
 * - always read-only (`read: true, write: false`)
 * - strictly sanitized (public HTTPS by default; loopback HTTP only when opted in for local tests)
 * - scoped to currently subscribed/active tree authors so servers are dropped on unsubscribe
 * - never overriding or mutating the viewer's own configured Blossom servers
 */

import {
  BLOSSOM_SERVER_LIST_KIND,
  isNewerReplaceableEvent,
  mergeBlossomServersWithAuthorReadServers,
  parseAuthorBlossomServerListEvent,
} from '@hashtree/nostr';
import type { BlossomServerConfig, SignedEvent } from './protocol';

const AUTHOR_BLOSSOM_CACHE_MAX_ENTRIES = 64;

interface CachedAuthorBlossomList {
  createdAt: number;
  id: string;
  urls: string[];
}

export interface AuthorBlossomTrackerConfig {
  enabled?: boolean;
  allowLoopbackHttp?: boolean;
  configuredServers?: readonly BlossomServerConfig[];
}

export interface AuthorBlossomUpdateResult {
  changed: boolean;
  effectiveServers: BlossomServerConfig[];
}

export class AuthorBlossomServerTracker {
  private enabled = true;
  private allowLoopbackHttp = false;
  private configuredServers: BlossomServerConfig[] = [];
  private readonly activeAuthors = new Set<string>();
  private readonly cache = new Map<string, CachedAuthorBlossomList>();
  private lastEffectiveHash = '';

  configure(config: AuthorBlossomTrackerConfig): AuthorBlossomUpdateResult {
    this.enabled = config.enabled !== false;
    this.allowLoopbackHttp = config.allowLoopbackHttp === true;
    this.configuredServers = (config.configuredServers ?? []).map(server => ({ ...server }));
    return this.computeUpdate();
  }

  isEnabled(): boolean {
    return this.enabled;
  }

  allowsLoopbackHttp(): boolean {
    return this.allowLoopbackHttp;
  }

  setConfiguredServers(servers: readonly BlossomServerConfig[]): AuthorBlossomUpdateResult {
    this.configuredServers = servers.map(server => ({ ...server }));
    return this.computeUpdate();
  }

  activateAuthor(pubkeyHex: string): AuthorBlossomUpdateResult {
    const normalized = pubkeyHex.trim().toLowerCase();
    if (!normalized) return this.unchanged();
    this.activeAuthors.add(normalized);
    return this.computeUpdate();
  }

  deactivateAuthor(pubkeyHex: string): AuthorBlossomUpdateResult {
    const normalized = pubkeyHex.trim().toLowerCase();
    if (!normalized || !this.activeAuthors.delete(normalized)) {
      return this.unchanged();
    }
    return this.computeUpdate();
  }

  handleEvent(event: SignedEvent): AuthorBlossomUpdateResult {
    if (!this.enabled || event.kind !== BLOSSOM_SERVER_LIST_KIND || typeof event.pubkey !== 'string') {
      return this.unchanged();
    }
    const pubkey = event.pubkey.trim().toLowerCase();
    if (!pubkey) return this.unchanged();

    const existing = this.cache.get(pubkey);
    if (!isNewerReplaceableEvent(event, existing)) {
      return this.unchanged();
    }

    const urls = parseAuthorBlossomServerListEvent(event, {
      expectedPubkey: pubkey,
      allowLoopbackHttp: this.allowLoopbackHttp,
    });
    if (urls === null) return this.unchanged();

    // Refresh LRU order and enforce bound.
    if (this.cache.has(pubkey)) {
      this.cache.delete(pubkey);
    } else if (this.cache.size >= AUTHOR_BLOSSOM_CACHE_MAX_ENTRIES) {
      const oldest = this.cache.keys().next().value;
      if (oldest !== undefined) this.cache.delete(oldest);
    }
    this.cache.set(pubkey, {
      createdAt: event.created_at ?? 0,
      id: event.id ?? '',
      urls,
    });

    if (!this.activeAuthors.has(pubkey)) {
      return this.unchanged();
    }
    return this.computeUpdate();
  }

  getCachedServers(pubkeyHex: string): string[] {
    return [...(this.cache.get(pubkeyHex.trim().toLowerCase())?.urls ?? [])];
  }

  getEffectiveServers(): BlossomServerConfig[] {
    if (!this.enabled || this.activeAuthors.size === 0) {
      return this.configuredServers.map(server => ({ ...server }));
    }

    const activeAuthorUrls: string[] = [];
    const seen = new Set<string>();
    for (const pubkey of this.activeAuthors) {
      const entry = this.cache.get(pubkey);
      if (!entry) continue;
      for (const url of entry.urls) {
        if (seen.has(url)) continue;
        seen.add(url);
        activeAuthorUrls.push(url);
      }
    }

    return mergeBlossomServersWithAuthorReadServers(this.configuredServers, activeAuthorUrls);
  }

  reset(): void {
    this.enabled = true;
    this.allowLoopbackHttp = false;
    this.configuredServers = [];
    this.activeAuthors.clear();
    this.cache.clear();
    this.lastEffectiveHash = '';
  }

  private unchanged(): AuthorBlossomUpdateResult {
    return { changed: false, effectiveServers: this.getEffectiveServers() };
  }

  private computeUpdate(): AuthorBlossomUpdateResult {
    const effectiveServers = this.getEffectiveServers();
    const nextHash = JSON.stringify(effectiveServers);
    const changed = nextHash !== this.lastEffectiveHash;
    this.lastEffectiveHash = nextHash;
    return { changed, effectiveServers };
  }
}
