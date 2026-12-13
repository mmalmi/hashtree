import type { CID, TreeVisibility } from '@hashtree/core';
import {
  fromHex,
  toHex,
  objectKeyFromHex,
  decryptKeyFromLink,
  nhashDecode,
  nhashEncode,
} from '@hashtree/core';

const HEX_32_RE = /^[0-9a-fA-F]{64}$/;
const KEY_HEX = /^[0-9a-fA-F]{64}(?:[0-9a-fA-F]{2})?$/;
const UNSAFE_URL_CHAR_RE = /[\u0000-\u001f\u007f\\?#]/;

function assertValidHtreeUrlPart(label: string, value: string, allowSlashes: boolean): void {
  if (!value || UNSAFE_URL_CHAR_RE.test(value)) {
    throw new Error(`Invalid Htree URI: invalid ${label}`);
  }
  if (!allowSlashes && value.includes('/')) {
    throw new Error(`Invalid Htree URI: invalid ${label}`);
  }
  const segments = value.split('/');
  if (segments.some((segment) => segment === '' || segment === '.' || segment === '..')) {
    throw new Error(`Invalid Htree URI: invalid ${label}`);
  }
}

export interface HtreeUrlParts {
  identifier: string;
  repo: string;
  visibility: TreeVisibility;
  linkKey?: string;
  autoGenerateLinkKey: boolean;
  /** Decoded immutable root CID when the URL targets `htree://nhash1...[/<name>]`. */
  immutableRoot?: CID;
}

export interface HtreeUrlOptions {
  visibility?: TreeVisibility;
  linkKey?: string;
  autoGenerateLinkKey?: boolean;
}

export interface HtreeNhashUrlParts {
  nhash: string;
  cid: CID;
  repo?: string;
}

export function isHtreeNhashUrl(uri: string): boolean {
  if (!uri.startsWith('htree://')) return false;
  const withoutScheme = uri.slice('htree://'.length);
  const firstSegment = withoutScheme.split('#', 1)[0].split('/', 1)[0];
  return firstSegment.startsWith('nhash1');
}

/**
 * Parse an immutable `htree://nhash1...[/<name>]` URL.
 */
export function parseHtreeNhashUrl(uri: string): HtreeNhashUrlParts {
  if (!uri.startsWith('htree://')) {
    throw new Error('Invalid Htree URI: must start with "htree://"');
  }
  const withoutScheme = uri.slice('htree://'.length);
  const [pathPart, fragment] = withoutScheme.split('#', 2);
  if (fragment) {
    throw new Error('Invalid Htree URI: immutable nhash URLs do not accept fragments');
  }
  const trimmed = pathPart.replace(/\/+$/, '');
  const slashIdx = trimmed.indexOf('/');
  const nhash = slashIdx >= 0 ? trimmed.slice(0, slashIdx) : trimmed;
  const repo = slashIdx >= 0 ? trimmed.slice(slashIdx + 1) : undefined;
  if (!nhash.startsWith('nhash1')) {
    throw new Error('Invalid Htree URI: expected nhash1 identifier');
  }
  assertValidHtreeUrlPart('nhash', nhash, false);
  if (repo !== undefined) {
    assertValidHtreeUrlPart('repository name', repo, true);
  }
  const cid = nhashDecode(nhash);
  return { nhash, cid, repo };
}

/**
 * Build an immutable read-only `htree://nhash1...[/<name>]` clone URL.
 */
export function buildHtreeNhashUrl(target: CID | string, repoName?: string): string {
  const nhash = typeof target === 'string' ? target : nhashEncode(target);
  if (!nhash.startsWith('nhash1')) {
    throw new Error('Invalid Htree nhash');
  }
  assertValidHtreeUrlPart('nhash', nhash, false);
  if (!repoName) {
    return `htree://${nhash}`;
  }
  const cleanName = repoName.replace(/^\/+|\/+$/g, '');
  if (!cleanName) {
    return `htree://${nhash}`;
  }
  assertValidHtreeUrlPart('repository name', cleanName, true);
  return `htree://${nhash}/${cleanName}`;
}

/**
 * Parse `htree://<identifier>/<repo>[#fragment]` or immutable `htree://nhash1...[/<name>]`.
 *
 * Supported fragments (mutable URLs only):
 * - #k=<64-or-66-hex-chars> (link-visible with explicit key)
 * - #link-visible (auto-generate key on push)
 * - #private (author-only)
 */
export function parseHtreeUrl(uri: string): HtreeUrlParts {
  if (!uri.startsWith('htree://')) {
    throw new Error('Invalid Htree URI: must start with "htree://"');
  }

  if (isHtreeNhashUrl(uri)) {
    const parsed = parseHtreeNhashUrl(uri);
    return {
      identifier: parsed.nhash,
      repo: parsed.repo ?? parsed.nhash,
      visibility: 'public',
      autoGenerateLinkKey: false,
      immutableRoot: parsed.cid,
    };
  }

  const withoutScheme = uri.slice('htree://'.length);
  const [pathPart, fragment] = withoutScheme.split('#', 2);

  let visibility: TreeVisibility = 'public';
  let linkKey: string | undefined;
  let autoGenerateLinkKey = false;

  if (fragment) {
    if (fragment === 'private') {
      visibility = 'private';
    } else if (fragment === 'link-visible') {
      visibility = 'link-visible';
      autoGenerateLinkKey = true;
    } else if (fragment.startsWith('k=')) {
      const keyHex = fragment.slice(2);
      if (!KEY_HEX.test(keyHex)) {
        throw new Error('Invalid Htree URI: secret key must be 64 or 66 hex characters');
      }
      visibility = 'link-visible';
      linkKey = keyHex.toLowerCase();
    } else {
      throw new Error('Invalid Htree URI: unknown fragment');
    }
  }

  const [identifier, ...repoParts] = pathPart.split('/');
  const repo = repoParts.join('/');

  if (!identifier) {
    throw new Error('Invalid Htree URI: identifier is required');
  }
  if (!repo) {
    throw new Error('Invalid Htree URI: repository name is required');
  }
  assertValidHtreeUrlPart('identifier', identifier, false);
  assertValidHtreeUrlPart('repository name', repo, true);

  return {
    identifier,
    repo,
    visibility,
    linkKey,
    autoGenerateLinkKey,
  };
}

/**
 * Build htree:// clone URL for the repository.
 */
export function buildHtreeUrl(identifier: string, repo: string, options: HtreeUrlOptions = {}): string {
  if (identifier.startsWith('nhash1')) {
    return buildHtreeNhashUrl(identifier, repo);
  }
  assertValidHtreeUrlPart('identifier', identifier, false);
  assertValidHtreeUrlPart('repository name', repo, true);
  let url = `htree://${identifier}/${repo}`;

  if (options.visibility === 'private') {
    url += '#private';
  } else if (options.visibility === 'link-visible') {
    if (options.linkKey) {
      const keyHex = options.linkKey;
      if (!KEY_HEX.test(keyHex)) {
        throw new Error('Invalid Htree URI: secret key must be 64 or 66 hex characters');
      }
      url += `#k=${keyHex.toLowerCase()}`;
    } else if (options.autoGenerateLinkKey) {
      url += '#link-visible';
    }
  }

  return url;
}

export function formatHtreeUrl(parts: HtreeUrlParts): string {
  if (parts.immutableRoot || parts.identifier.startsWith('nhash1')) {
    const repoName = parts.repo && parts.repo !== parts.identifier ? parts.repo : undefined;
    return buildHtreeNhashUrl(parts.immutableRoot ?? parts.identifier, repoName);
  }
  return buildHtreeUrl(parts.identifier, parts.repo, {
    visibility: parts.visibility,
    linkKey: parts.linkKey,
    autoGenerateLinkKey: parts.autoGenerateLinkKey,
  });
}

export interface HtreeVisibilityInfo {
  visibility: TreeVisibility;
  rootKey?: string;
  encryptedKey?: string;
  keyId?: string;
  selfEncryptedKey?: string;
  selfEncryptedLinkKey?: string;
}

interface ParsedHtreeTags extends HtreeVisibilityInfo {
  hashTag?: string;
}

function parseHtreeTags(tags: string[][]): ParsedHtreeTags {
  let hashTag: string | undefined;
  let rootKey: string | undefined;
  let encryptedKey: string | undefined;
  let keyId: string | undefined;
  let selfEncryptedKey: string | undefined;
  let selfEncryptedLinkKey: string | undefined;

  for (let i = 0; i < tags.length; i += 1) {
    const tag = tags[i];
    if (!tag) continue;
    const name = tag[0];
    if (name === 'hash') {
      if (hashTag === undefined) hashTag = tag[1];
    } else if (name === 'key') {
      if (rootKey === undefined) rootKey = tag[1];
    } else if (name === 'encryptedKey') {
      if (encryptedKey === undefined) encryptedKey = tag[1];
    } else if (name === 'keyId') {
      if (keyId === undefined) keyId = tag[1];
    } else if (name === 'selfEncryptedKey') {
      if (selfEncryptedKey === undefined) selfEncryptedKey = tag[1];
    } else if (name === 'selfEncryptedLinkKey') {
      if (selfEncryptedLinkKey === undefined) selfEncryptedLinkKey = tag[1];
    }
  }

  let visibility: TreeVisibility;
  if (encryptedKey) {
    visibility = 'link-visible';
  } else if (selfEncryptedKey) {
    visibility = 'private';
  } else {
    visibility = 'public';
  }

  return { hashTag, visibility, rootKey, encryptedKey, keyId, selfEncryptedKey, selfEncryptedLinkKey };
}

/**
 * Parse visibility from Nostr event tags.
 */
export function parseHtreeVisibility(tags: string[][]): HtreeVisibilityInfo {
  const { visibility, rootKey, encryptedKey, keyId, selfEncryptedKey, selfEncryptedLinkKey } = parseHtreeTags(tags);
  return { visibility, rootKey, encryptedKey, keyId, selfEncryptedKey, selfEncryptedLinkKey };
}

export interface ResolveHtreeRootCidOptions {
  tags: string[][];
  content?: string;
  linkKey?: Uint8Array;
  requirePrivate?: boolean;
  decryptSelfKey?: (payload: string) => Promise<string | Uint8Array>;
}

/**
 * Resolve the root CID from a hashtree event.
 */
export async function resolveHtreeRootCid(options: ResolveHtreeRootCidOptions): Promise<CID> {
  const { tags, content, linkKey, requirePrivate, decryptSelfKey } = options;

  const parsed = parseHtreeTags(tags);
  const rootHashHex = (parsed.hashTag ?? content ?? '').trim();

  if (!HEX_32_RE.test(rootHashHex)) {
    throw new Error('Invalid Htree root hash');
  }

  const rootHash = fromHex(rootHashHex.toLowerCase());
  const visibility = parsed;

  if (visibility.encryptedKey) {
    if (!linkKey) {
      throw new Error('Htree repository requires a secret key');
    }
    if (!KEY_HEX.test(visibility.encryptedKey)) throw new Error('Invalid Htree link-visible key');
    const unmasked = await decryptKeyFromLink(fromHex(visibility.encryptedKey), linkKey);
    if (!unmasked) throw new Error('Invalid Htree link-visible key');
    return { hash: rootHash, key: unmasked };
  }

  if (visibility.selfEncryptedKey) {
    if (!requirePrivate) {
      throw new Error('Htree repository is private');
    }
    if (!decryptSelfKey) {
      throw new Error('Decrypt callback required for private Htree repositories');
    }
    const decrypted = await decryptSelfKey(visibility.selfEncryptedKey);
    const decryptedHex = typeof decrypted === 'string' ? decrypted : toHex(decrypted);
    let keyBytes: Uint8Array;
    try {
      keyBytes = objectKeyFromHex(decryptedHex);
    } catch (cause) {
      throw new Error('Invalid decrypted Htree key', { cause });
    }
    return { hash: rootHash, key: keyBytes };
  }

  if (visibility.rootKey) {
    return { hash: rootHash, key: objectKeyFromHex(visibility.rootKey) };
  }

  return { hash: rootHash };
}

export * from './reader/index.js';
