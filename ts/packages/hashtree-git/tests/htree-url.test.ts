import { describe, it, expect } from 'vitest';
import { nhashEncode, toHex } from '@hashtree/core';
import {
  buildHtreeNhashUrl,
  buildHtreeUrl,
  formatHtreeUrl,
  isHtreeNhashUrl,
  parseHtreeNhashUrl,
  parseHtreeUrl,
} from '../src/index.js';

const KEY_HEX = '0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef';

describe('htree url helpers', () => {
  it('parses public urls', () => {
    const parsed = parseHtreeUrl('htree://npub1deadbeef/repo');
    expect(parsed.identifier).toBe('npub1deadbeef');
    expect(parsed.repo).toBe('repo');
    expect(parsed.visibility).toBe('public');
    expect(parsed.linkKey).toBeUndefined();
    expect(parsed.autoGenerateLinkKey).toBe(false);
  });

  it('parses private urls', () => {
    const parsed = parseHtreeUrl('htree://self/repo#private');
    expect(parsed.visibility).toBe('private');
    expect(parsed.linkKey).toBeUndefined();
    expect(parsed.autoGenerateLinkKey).toBe(false);
  });

  it('parses link-visible urls', () => {
    const parsed = parseHtreeUrl('htree://npub1deadbeef/repo#link-visible');
    expect(parsed.visibility).toBe('link-visible');
    expect(parsed.linkKey).toBeUndefined();
    expect(parsed.autoGenerateLinkKey).toBe(true);
  });

  it('parses link-visible urls with key', () => {
    const parsed = parseHtreeUrl(`htree://npub1deadbeef/repo#k=${KEY_HEX.toUpperCase()}`);
    expect(parsed.visibility).toBe('link-visible');
    expect(parsed.linkKey).toBe(KEY_HEX);
    expect(parsed.autoGenerateLinkKey).toBe(false);
  });

  it('throws for invalid url', () => {
    expect(() => parseHtreeUrl('nostr://npub1deadbeef/repo')).toThrow();
    expect(() => parseHtreeUrl('htree://npub1deadbeef')).toThrow();
    expect(() => parseHtreeUrl('htree://npub1deadbeef/repo#k=bad')).toThrow();
  });

  it('builds urls', () => {
    expect(buildHtreeUrl('npub1deadbeef', 'repo')).toBe('htree://npub1deadbeef/repo');
    expect(buildHtreeUrl('npub1deadbeef', 'repo', { visibility: 'private' })).toBe('htree://npub1deadbeef/repo#private');
    expect(buildHtreeUrl('npub1deadbeef', 'repo', { visibility: 'link-visible', autoGenerateLinkKey: true })).toBe('htree://npub1deadbeef/repo#link-visible');
    expect(buildHtreeUrl('npub1deadbeef', 'repo', { visibility: 'link-visible', linkKey: KEY_HEX })).toBe(`htree://npub1deadbeef/repo#k=${KEY_HEX}`);
  });

  it('rejects invalid key when building', () => {
    expect(() => buildHtreeUrl('npub1deadbeef', 'repo', { visibility: 'link-visible', linkKey: 'bad' })).toThrow();
  });

  it('builds and parses immutable nhash urls', () => {
    const hash = new Uint8Array(32).fill(0xab);
    const key = new Uint8Array(32).fill(0xcd);
    const nhash = nhashEncode({ hash, key });

    const bare = buildHtreeNhashUrl({ hash, key });
    expect(bare).toBe(`htree://${nhash}`);
    expect(isHtreeNhashUrl(bare)).toBe(true);

    const named = buildHtreeNhashUrl({ hash, key }, 'my-repo');
    expect(named).toBe(`htree://${nhash}/my-repo`);

    const parsedBare = parseHtreeUrl(bare);
    expect(parsedBare.identifier).toBe(nhash);
    expect(parsedBare.repo).toBe(nhash);
    expect(parsedBare.immutableRoot).toBeDefined();
    expect(toHex(parsedBare.immutableRoot!.hash)).toBe('ab'.repeat(32));
    expect(toHex(parsedBare.immutableRoot!.key!)).toBe('cd'.repeat(32));
    expect(formatHtreeUrl(parsedBare)).toBe(bare);

    const parsedNamed = parseHtreeUrl(named);
    expect(parsedNamed.repo).toBe('my-repo');
    expect(formatHtreeUrl(parsedNamed)).toBe(named);

    const direct = parseHtreeNhashUrl(named);
    expect(direct.nhash).toBe(nhash);
    expect(direct.repo).toBe('my-repo');

    expect(() => parseHtreeUrl(`${named}#private`)).toThrow();
    expect(() => parseHtreeUrl(`${named}#k=${KEY_HEX}`)).toThrow();
  });
});
