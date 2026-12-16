import { describe, expect, it } from 'vitest';
import {
  BLOSSOM_SERVER_LIST_KIND,
  buildBlossomServerListEventTemplate,
  isNewerReplaceableEvent,
  mergeBlossomServersForPublish,
  mergeBlossomServersWithAuthorReadServers,
  mergeBlossomServersWithOwnServers,
  parseAuthorBlossomServerListEvent,
  sanitizeAuthorBlossomServerUrl,
  selectLatestBlossomServers,
} from '../src/blossomServers.js';

describe('BUD-03 author Blossom server list helpers', () => {
  it('accepts public HTTPS URLs and normalizes case and trailing slashes', () => {
    expect(sanitizeAuthorBlossomServerUrl('https://img.sprovoost.nl/')).toBe('https://img.sprovoost.nl');
    expect(sanitizeAuthorBlossomServerUrl('  HTTPS://CDN.Example.COM:8443/blossom///  '))
      .toBe('https://cdn.example.com:8443/blossom');
    expect(sanitizeAuthorBlossomServerUrl('https://1.1.1.1/')).toBe('https://1.1.1.1');
    expect(sanitizeAuthorBlossomServerUrl('https://[2606:4700:4700::1111]/')).toBe('https://[2606:4700:4700::1111]');
  });

  it.each([
    'http://img.sprovoost.nl',
    'http://127.0.0.1:8080',
    'http://localhost:8080',
    'https://localhost:8443',
    'https://sub.localhost',
    'https://localhost.',
    'https://printer.local',
    'https://service.internal',
    'https://router',
    'https://127.0.0.1',
    'https://127.1',
    'https://0x7f000001',
    'https://0.0.0.0',
    'https://10.0.0.1',
    'https://100.64.0.1',
    'https://169.254.169.254',
    'https://172.16.0.1',
    'https://192.168.1.1',
    'https://224.0.0.1',
    'https://[::1]',
    'https://[::]',
    'https://[::ffff:127.0.0.1]',
    'https://[fc00::1]',
    'https://[fd12::1]',
    'https://[fe80::1]',
    'https://[2001:db8::1]',
    'https://user:pass@img.sprovoost.nl',
    'https://img.sprovoost.nl/?foo=bar',
    'https://img.sprovoost.nl/#frag',
    'javascript:alert(1)',
    'file:///etc/passwd',
    '',
  ])('rejects unsafe or non-public URL %s in production mode', (raw) => {
    expect(sanitizeAuthorBlossomServerUrl(raw)).toBeNull();
  });

  it('allows loopback HTTP only when explicitly enabled for local tests', () => {
    expect(sanitizeAuthorBlossomServerUrl('http://127.0.0.1:18780/', { allowLoopbackHttp: true }))
      .toBe('http://127.0.0.1:18780');
    expect(sanitizeAuthorBlossomServerUrl('http://localhost:18780/', { allowLoopbackHttp: true }))
      .toBe('http://localhost:18780');
    expect(sanitizeAuthorBlossomServerUrl('http://img.sprovoost.nl/', { allowLoopbackHttp: true }))
      .toBeNull();
    expect(sanitizeAuthorBlossomServerUrl('http://192.168.1.5:8080/', { allowLoopbackHttp: true }))
      .toBeNull();
  });

  it('parses kind 10063 server tags, deduplicates, filters unsafe URLs, and enforces cap', () => {
    const pubkey = 'a'.repeat(64);
    const urls = parseAuthorBlossomServerListEvent({
      kind: BLOSSOM_SERVER_LIST_KIND,
      pubkey,
      tags: [
        ['alt', 'File servers'],
        ['server', 'https://img.sprovoost.nl/'],
        ['server', 'https://img.sprovoost.nl'],
        ['server', 'http://127.0.0.1:8080'],
        ['server', 'https://one.example.com/'],
        ['server', 'https://two.example.com/'],
        ['server', 'https://three.example.com/'],
        ['server', 'https://four.example.com/'],
        ['server', 'https://five.example.com/'],
        ['server', 'https://six.example.com/'],
      ],
    }, { expectedPubkey: pubkey });

    expect(urls).toEqual([
      'https://img.sprovoost.nl',
      'https://one.example.com',
      'https://two.example.com',
      'https://three.example.com',
      'https://four.example.com',
      'https://five.example.com',
    ]);
  });

  it('orders replaceable events by created_at descending then smaller id', () => {
    const current = { createdAt: 100, id: 'b'.repeat(64) };
    expect(isNewerReplaceableEvent({ created_at: 101, id: 'z'.repeat(64) }, current)).toBe(true);
    expect(isNewerReplaceableEvent({ created_at: 99, id: 'a'.repeat(64) }, current)).toBe(false);
    expect(isNewerReplaceableEvent({ created_at: 100, id: 'a'.repeat(64) }, current)).toBe(true);
    expect(isNewerReplaceableEvent({ created_at: 100, id: 'c'.repeat(64) }, current)).toBe(false);
  });

  it('merges author read-only servers without overriding viewer config', () => {
    const configured = [
      { url: 'https://upload.iris.to', read: false, write: true },
      { url: 'https://cdn.iris.to/', read: true, write: false },
      { url: 'https://disabled.example.com', read: false, write: false },
    ];
    const merged = mergeBlossomServersWithAuthorReadServers(configured, [
      'https://cdn.iris.to',
      'https://disabled.example.com/',
      'https://img.sprovoost.nl/',
    ]);
    expect(merged).toEqual([
      { url: 'https://upload.iris.to', read: false, write: true },
      { url: 'https://cdn.iris.to/', read: true, write: false },
      { url: 'https://disabled.example.com', read: false, write: false },
      { url: 'https://img.sprovoost.nl', read: true, write: false },
    ]);
  });

  it('merges Blossom servers for publish without clobbering existing valid servers', () => {
    const existing = [
      'https://blossom.primal.net/',
      'http://127.0.0.1:8080',
      'https://cdn.iris.to',
    ];
    const additions = [
      'https://img.sprovoost.nl/',
      'https://blossom.primal.net',
      'https://192.168.1.5',
    ];

    expect(mergeBlossomServersForPublish(existing, additions)).toEqual([
      'https://blossom.primal.net',
      'https://cdn.iris.to',
      'https://img.sprovoost.nl',
    ]);

    expect(mergeBlossomServersForPublish(existing, additions, { replace: true })).toEqual([
      'https://img.sprovoost.nl',
      'https://blossom.primal.net',
    ]);
  });

  it('builds kind 10063 event template with sanitized server tags and monotonic created_at', () => {
    const template = buildBlossomServerListEventTemplate(
      [
        'https://img.sprovoost.nl/',
        'http://127.0.0.1:8080',
        'https://img.sprovoost.nl',
        'https://cdn.iris.to/',
      ],
      {
        createdAt: 1000,
        latestExistingCreatedAt: 1050,
      },
    );

    expect(template).toEqual({
      kind: BLOSSOM_SERVER_LIST_KIND,
      created_at: 1051,
      tags: [
        ['alt', 'File servers used by the user'],
        ['server', 'https://img.sprovoost.nl'],
        ['server', 'https://cdn.iris.to'],
      ],
      content: '',
    });
  });

  it('selects latest replaceable kind 10063 event and merges own write servers', () => {
    const pubkey = 'a'.repeat(64);
    const selected = selectLatestBlossomServers(
      [
        {
          kind: BLOSSOM_SERVER_LIST_KIND,
          pubkey,
          created_at: 100,
          id: '1'.repeat(64),
          tags: [['server', 'https://old.example.com']],
        },
        {
          kind: BLOSSOM_SERVER_LIST_KIND,
          pubkey: 'b'.repeat(64),
          created_at: 300,
          id: '3'.repeat(64),
          tags: [['server', 'https://other.example.com']],
        },
        {
          kind: BLOSSOM_SERVER_LIST_KIND,
          pubkey,
          created_at: 200,
          id: '2'.repeat(64),
          tags: [
            ['server', 'https://blossom.primal.net/'],
            ['server', 'https://my-blossom.example.com/'],
            ['server', 'http://127.0.0.1:8080/'],
          ],
        },
      ],
      { expectedPubkey: pubkey },
    );

    expect(selected).toEqual([
      'https://blossom.primal.net',
      'https://my-blossom.example.com',
    ]);

    const configured = [
      { url: 'https://cdn.iris.to', read: true, write: false },
      { url: 'https://blossom.primal.net', read: true, write: false },
      { url: 'https://upload.iris.to', read: false, write: true },
    ];
    expect(mergeBlossomServersWithOwnServers(configured, selected)).toEqual([
      { url: 'https://cdn.iris.to', read: true, write: false },
      { url: 'https://blossom.primal.net', read: true, write: true },
      { url: 'https://upload.iris.to', read: false, write: true },
      { url: 'https://my-blossom.example.com', read: true, write: true },
    ]);

    expect(
      mergeBlossomServersWithOwnServers(configured, selected, { promoteExistingToWrite: false }),
    ).toEqual([
      { url: 'https://cdn.iris.to', read: true, write: false },
      { url: 'https://blossom.primal.net', read: true, write: false },
      { url: 'https://upload.iris.to', read: false, write: true },
      { url: 'https://my-blossom.example.com', read: true, write: true },
    ]);
  });
});
