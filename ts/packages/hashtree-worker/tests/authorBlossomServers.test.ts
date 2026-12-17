import { describe, expect, it } from 'vitest';
import { BLOSSOM_SERVER_LIST_KIND } from '@hashtree/nostr';
import { AuthorBlossomServerTracker } from '../src/relay/authorBlossomServers.js';
import type { SignedEvent } from '../src/relay/protocol.js';

const AUTHOR_A = 'a'.repeat(64);
const AUTHOR_B = 'b'.repeat(64);

function makeBlossomEvent(
  pubkey: string,
  tags: string[][],
  overrides: Partial<SignedEvent> = {},
): SignedEvent {
  return {
    id: overrides.id ?? 'f'.repeat(64),
    pubkey,
    created_at: overrides.created_at ?? 1700000000,
    kind: overrides.kind ?? BLOSSOM_SERVER_LIST_KIND,
    tags,
    content: '',
    sig: '0'.repeat(128),
  };
}

describe('AuthorBlossomServerTracker', () => {
  it('merges active author BUD-03 servers as read-only and drops them on deactivate', () => {
    const tracker = new AuthorBlossomServerTracker();
    const configured = [
      { url: 'https://upload.iris.to', read: false, write: true },
      { url: 'https://cdn.iris.to', read: true, write: false },
    ];

    expect(tracker.configure({ configuredServers: configured })).toEqual({
      changed: true,
      effectiveServers: configured,
    });

    // Event for inactive author is cached without affecting effective servers.
    const cachedOnly = tracker.handleEvent(makeBlossomEvent(AUTHOR_A, [
      ['server', 'https://img.sprovoost.nl/'],
      ['server', 'http://127.0.0.1:8080/'],
    ], { created_at: 100, id: '2'.repeat(64) }));
    expect(cachedOnly.changed).toBe(false);
    expect(cachedOnly.effectiveServers).toEqual(configured);

    // Activating the author appends its sanitized server as read-only.
    const activated = tracker.activateAuthor(AUTHOR_A);
    expect(activated.changed).toBe(true);
    expect(activated.effectiveServers).toEqual([
      ...configured,
      { url: 'https://img.sprovoost.nl', read: true, write: false },
    ]);

    // Older replaceable event is ignored.
    const stale = tracker.handleEvent(makeBlossomEvent(AUTHOR_A, [
      ['server', 'https://stale.example.com/'],
    ], { created_at: 90, id: '1'.repeat(64) }));
    expect(stale.changed).toBe(false);

    // Newer replaceable event updates the active server list.
    const updated = tracker.handleEvent(makeBlossomEvent(AUTHOR_A, [
      ['server', 'https://mirror.example.com/'],
    ], { created_at: 200, id: '3'.repeat(64) }));
    expect(updated.changed).toBe(true);
    expect(updated.effectiveServers).toEqual([
      ...configured,
      { url: 'https://mirror.example.com', read: true, write: false },
    ]);

    // Updating viewer config preserves active author servers without overriding viewer flags.
    const reconfigured = tracker.setConfiguredServers([
      { url: 'https://mirror.example.com', read: false, write: false },
      { url: 'https://cdn.iris.to', read: true, write: false },
    ]);
    expect(reconfigured.changed).toBe(true);
    expect(reconfigured.effectiveServers).toEqual([
      { url: 'https://mirror.example.com', read: false, write: false },
      { url: 'https://cdn.iris.to', read: true, write: false },
    ]);

    // Restore configured servers and deactivate author -> drops author server cleanly.
    tracker.setConfiguredServers(configured);
    const deactivated = tracker.deactivateAuthor(AUTHOR_A);
    expect(deactivated.changed).toBe(true);
    expect(deactivated.effectiveServers).toEqual(configured);
  });

  it('respects discoverAuthorBlossomServers = false opt-out', () => {
    const tracker = new AuthorBlossomServerTracker();
    const configured = [{ url: 'https://cdn.iris.to', read: true, write: false }];
    tracker.configure({ enabled: false, configuredServers: configured });
    tracker.activateAuthor(AUTHOR_B);

    const res = tracker.handleEvent(makeBlossomEvent(AUTHOR_B, [
      ['server', 'https://img.sprovoost.nl/'],
    ]));
    expect(res.changed).toBe(false);
    expect(res.effectiveServers).toEqual(configured);
  });

  it('allows loopback HTTP only when allowLoopbackHttp is explicitly enabled', () => {
    const tracker = new AuthorBlossomServerTracker();
    tracker.configure({
      enabled: true,
      allowLoopbackHttp: true,
      configuredServers: [],
    });
    tracker.activateAuthor(AUTHOR_A);
    const res = tracker.handleEvent(makeBlossomEvent(AUTHOR_A, [
      ['server', 'http://127.0.0.1:18780/'],
      ['server', 'http://192.168.1.2:8080/'],
    ]));
    expect(res.changed).toBe(true);
    expect(res.effectiveServers).toEqual([
      { url: 'http://127.0.0.1:18780', read: true, write: false },
    ]);
  });

  it('merges signed-in user own BUD-03 servers as read+write, handles opt-out and account switch', () => {
    const tracker = new AuthorBlossomServerTracker();
    const configured = [
      { url: 'https://cdn.iris.to', read: true, write: false },
      { url: 'https://blossom.primal.net', read: true, write: false },
      { url: 'https://upload.iris.to', read: false, write: true },
    ];
    tracker.configure({
      enabled: true,
      discoverOwnServers: true,
      ownPubkey: AUTHOR_A,
      configuredServers: configured,
    });

    const ownUpdate = tracker.handleEvent(makeBlossomEvent(AUTHOR_A, [
      ['server', 'https://blossom.primal.net/'],
      ['server', 'https://my-blossom.example.com/'],
    ], { created_at: 300, id: '4'.repeat(64) }));

    expect(ownUpdate.changed).toBe(true);
    expect(ownUpdate.effectiveServers).toEqual([
      { url: 'https://cdn.iris.to', read: true, write: false },
      { url: 'https://blossom.primal.net', read: true, write: true },
      { url: 'https://upload.iris.to', read: false, write: true },
      { url: 'https://my-blossom.example.com', read: true, write: true },
    ]);

    // Switching accounts drops AUTHOR_A's write servers cleanly.
    const switched = tracker.setOwnPubkey(AUTHOR_B);
    expect(switched.changed).toBe(true);
    expect(switched.effectiveServers).toEqual(configured);

    // Opt-out disables own kind 10063 discovery even if own events arrive.
    tracker.configure({
      enabled: false,
      discoverOwnServers: false,
      ownPubkey: AUTHOR_A,
      configuredServers: configured,
    });
    const optedOut = tracker.handleEvent(makeBlossomEvent(AUTHOR_A, [
      ['server', 'https://ignored.example.com/'],
    ], { created_at: 400, id: '5'.repeat(64) }));
    expect(optedOut.changed).toBe(false);
    expect(optedOut.effectiveServers).toEqual(configured);
  });

  it('gates remote author read servers using optional isAuthorTrusted predicate', () => {
    const trusted = new Set<string>([AUTHOR_A]);
    const tracker = new AuthorBlossomServerTracker();
    const configured = [{ url: 'https://cdn.iris.to', read: true, write: false }];
    tracker.configure({
      enabled: true,
      isAuthorTrusted: pubkey => trusted.has(pubkey),
      configuredServers: configured,
    });
    tracker.activateAuthor(AUTHOR_A);
    tracker.activateAuthor(AUTHOR_B);

    tracker.handleEvent(makeBlossomEvent(AUTHOR_A, [['server', 'https://trusted.example.com']], { created_at: 100, id: 'a'.repeat(64) }));
    const res = tracker.handleEvent(makeBlossomEvent(AUTHOR_B, [['server', 'https://untrusted.example.com']], { created_at: 100, id: 'b'.repeat(64) }));
    expect(res.effectiveServers).toEqual([
      { url: 'https://cdn.iris.to', read: true, write: false },
      { url: 'https://trusted.example.com', read: true, write: false },
    ]);

    // Promoting AUTHOR_B to trusted + refresh immediately activates their cached read server.
    trusted.add(AUTHOR_B);
    const refreshed = tracker.refresh();
    expect(refreshed.changed).toBe(true);
    expect(refreshed.effectiveServers).toEqual([
      { url: 'https://cdn.iris.to', read: true, write: false },
      { url: 'https://trusted.example.com', read: true, write: false },
      { url: 'https://untrusted.example.com', read: true, write: false },
    ]);
  });

  it('toggles own BUD-03 discovery live via setDiscoverOwnServers while retaining cached list for UI display', () => {
    const tracker = new AuthorBlossomServerTracker();
    tracker.configure({
      enabled: true,
      discoverOwnServers: true,
      ownPubkey: AUTHOR_A,
      configuredServers: [{ url: 'https://upload.iris.to', read: false, write: true }],
    });
    tracker.handleEvent(makeBlossomEvent(AUTHOR_A, [['server', 'https://my-blossom.example.com']], { created_at: 100 }));
    expect(tracker.getEffectiveServers()).toEqual([
      { url: 'https://upload.iris.to', read: false, write: true },
      { url: 'https://my-blossom.example.com', read: true, write: true },
    ]);

    const disabled = tracker.setDiscoverOwnServers(false);
    expect(disabled.changed).toBe(true);
    expect(disabled.effectiveServers).toEqual([
      { url: 'https://upload.iris.to', read: false, write: true },
    ]);
    expect(tracker.getOwnServers()).toEqual([]);
    expect(tracker.getCachedOwnServers()).toEqual(['https://my-blossom.example.com']);

    const reenabled = tracker.setDiscoverOwnServers(true);
    expect(reenabled.changed).toBe(true);
    expect(reenabled.effectiveServers).toEqual([
      { url: 'https://upload.iris.to', read: false, write: true },
      { url: 'https://my-blossom.example.com', read: true, write: true },
    ]);
  });
});
