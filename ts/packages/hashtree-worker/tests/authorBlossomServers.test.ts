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
});
