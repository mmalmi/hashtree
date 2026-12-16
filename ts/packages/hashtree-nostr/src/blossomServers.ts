/**
 * BUD-03 (kind 10063) author Blossom server list parsing, sanitization, and merging.
 */

export const BLOSSOM_SERVER_LIST_KIND = 10063;
export const MAX_AUTHOR_BLOSSOM_SERVERS = 6;

export interface BlossomServerConfigLike {
  url: string;
  read?: boolean;
  write?: boolean;
  preferBatchReads?: boolean;
}

export interface BlossomServerListEventLike {
  id?: string;
  pubkey?: string;
  created_at?: number;
  kind?: number;
  tags?: string[][];
}

export interface SanitizeAuthorBlossomUrlOptions {
  /** Allow loopback HTTP/HTTPS origins (127.0.0.1, localhost, ::1). Use only in local tests. */
  allowLoopbackHttp?: boolean;
}

export interface ParseAuthorBlossomEventOptions extends SanitizeAuthorBlossomUrlOptions {
  expectedPubkey?: string;
  maxServers?: number;
}

function normalizeServerUrl(url: string): string {
  return url.trim().replace(/\/+$/, '');
}

function isIpv4Literal(host: string): boolean {
  return /^\d{1,3}\.\d{1,3}\.\d{1,3}\.\d{1,3}$/.test(host);
}

function isPrivateOrReservedIpv4(host: string): boolean {
  const parts = host.split('.').map(part => Number(part));
  if (parts.length !== 4 || parts.some(part => !Number.isInteger(part) || part < 0 || part > 255)) {
    return true;
  }
  const [a, b, c] = parts;
  if (a === 0 || a === 10 || a === 127) return true;
  if (a === 100 && b >= 64 && b <= 127) return true; // CGNAT 100.64.0.0/10
  if (a === 169 && b === 254) return true; // Link-local / metadata 169.254.0.0/16
  if (a === 172 && b >= 16 && b <= 31) return true; // RFC1918 172.16.0.0/12
  if (a === 192 && b === 0 && (c === 0 || c === 2)) return true; // IETF / TEST-NET-1
  if (a === 192 && b === 168) return true; // RFC1918 192.168.0.0/16
  if (a === 198 && (b === 18 || b === 19)) return true; // Benchmarking 198.18.0.0/15
  if (a === 198 && b === 51 && c === 100) return true; // TEST-NET-2
  if (a === 203 && b === 0 && c === 113) return true; // TEST-NET-3
  if (a >= 224) return true; // Multicast / reserved / broadcast
  return false;
}

function isPublicGlobalUnicastIpv6(host: string): boolean {
  if (!host || host.startsWith(':')) return false;
  const segments = host.split(':');
  const firstSegment = segments[0] ?? '';
  if (!/^[0-9a-f]{1,4}$/.test(firstSegment)) return false;
  const firstHextet = Number.parseInt(firstSegment, 16);
  // Global unicast range is 2000::/3 (0x2000..0x3fff).
  if (firstHextet < 0x2000 || firstHextet > 0x3fff) return false;
  // Exclude RFC 3849 documentation prefix 2001:db8::/32.
  if (firstHextet === 0x2001) {
    const secondSegment = segments[1] ?? '';
    if (/^[0-9a-f]{1,4}$/.test(secondSegment) && Number.parseInt(secondSegment, 16) === 0x0db8) {
      return false;
    }
  }
  return true;
}

function isLoopbackHost(host: string): boolean {
  return host === 'localhost'
    || host.endsWith('.localhost')
    || host === '127.0.0.1'
    || /^127\.\d{1,3}\.\d{1,3}\.\d{1,3}$/.test(host)
    || host === '::1';
}

function isAllowedPublicHostname(rawHostname: string): boolean {
  const lower = rawHostname.toLowerCase();
  const isBracketedIpv6 = lower.startsWith('[') && lower.endsWith(']');
  const unbracketed = isBracketedIpv6 ? lower.slice(1, -1) : lower;
  const host = unbracketed.replace(/\.+$/, '');
  if (!host) return false;

  if (isLoopbackHost(host)) return false;
  if (
    host === 'local'
    || host.endsWith('.local')
    || host.endsWith('.internal')
    || host.endsWith('.home.arpa')
  ) {
    return false;
  }

  if (isBracketedIpv6 || host.includes(':')) {
    return isPublicGlobalUnicastIpv6(host);
  }

  if (isIpv4Literal(host)) {
    return !isPrivateOrReservedIpv4(host);
  }

  // Require a multi-label DNS hostname (reject bare single-label intranet hosts).
  if (!host.includes('.') || host.startsWith('.') || host.includes('..')) {
    return false;
  }

  return true;
}

function isAllowedTestLoopbackHost(rawHostname: string): boolean {
  const lower = rawHostname.toLowerCase();
  const unbracketed = lower.startsWith('[') && lower.endsWith(']') ? lower.slice(1, -1) : lower;
  const host = unbracketed.replace(/\.+$/, '');
  return host === 'localhost' || host === '127.0.0.1' || host === '::1';
}

/**
 * Sanitize an untrusted author-advertised BUD-03 Blossom server URL.
 * Production allows only public HTTPS servers without credentials, queries, or fragments.
 * Loopback HTTP/HTTPS is accepted only when explicitly enabled for local tests.
 */
export function sanitizeAuthorBlossomServerUrl(
  raw: unknown,
  options: SanitizeAuthorBlossomUrlOptions = {},
): string | null {
  if (typeof raw !== 'string') return null;
  const trimmed = raw.trim();
  if (!trimmed) return null;

  let parsed: URL;
  try {
    parsed = new URL(trimmed);
  } catch {
    return null;
  }

  if (parsed.username || parsed.password) return null;
  if (parsed.search || parsed.hash) return null;

  if (parsed.protocol === 'https:') {
    if (!isAllowedPublicHostname(parsed.hostname)) {
      if (!(options.allowLoopbackHttp && isAllowedTestLoopbackHost(parsed.hostname))) {
        return null;
      }
    }
  } else if (parsed.protocol === 'http:') {
    if (!(options.allowLoopbackHttp && isAllowedTestLoopbackHost(parsed.hostname))) {
      return null;
    }
  } else {
    return null;
  }

  return normalizeServerUrl(parsed.href);
}

/**
 * NIP-01 replaceable event ordering: higher created_at wins; on ties, smaller event id wins.
 */
export function isNewerReplaceableEvent(
  candidate: { created_at?: number; id?: string },
  current: { createdAt: number; id: string } | null | undefined,
): boolean {
  const createdAt = typeof candidate.created_at === 'number' && Number.isFinite(candidate.created_at)
    ? candidate.created_at
    : 0;
  const id = typeof candidate.id === 'string' ? candidate.id : '';
  if (!current) return true;
  if (createdAt !== current.createdAt) return createdAt > current.createdAt;
  if (!id || !current.id) return false;
  return id < current.id;
}

/**
 * Parse sanitized Blossom read server URLs from a BUD-03 kind 10063 event.
 * Returns null if the event is not a matching kind 10063 event; returns [] if valid with no usable servers.
 */
export function parseAuthorBlossomServerListEvent(
  event: BlossomServerListEventLike | null | undefined,
  options: ParseAuthorBlossomEventOptions = {},
): string[] | null {
  if (!event || event.kind !== BLOSSOM_SERVER_LIST_KIND || !Array.isArray(event.tags)) {
    return null;
  }
  if (options.expectedPubkey && event.pubkey !== options.expectedPubkey) {
    return null;
  }

  const maxServers = options.maxServers ?? MAX_AUTHOR_BLOSSOM_SERVERS;
  const servers: string[] = [];
  const seen = new Set<string>();

  for (const tag of event.tags) {
    if (!Array.isArray(tag) || tag[0] !== 'server' || typeof tag[1] !== 'string') continue;
    const sanitized = sanitizeAuthorBlossomServerUrl(tag[1], options);
    if (!sanitized || seen.has(sanitized)) continue;
    seen.add(sanitized);
    servers.push(sanitized);
    if (servers.length >= maxServers) break;
  }

  return servers;
}

/**
 * Select the newest NIP-01 replaceable BUD-03 kind 10063 event from an event set
 * and return its sanitized Blossom server URLs.
 */
export function selectLatestBlossomServers(
  events: Iterable<BlossomServerListEventLike | null | undefined>,
  options: ParseAuthorBlossomEventOptions = {},
): string[] {
  let latest: { createdAt: number; id: string; urls: string[] } | null = null;
  for (const event of events) {
    if (!event || event.kind !== BLOSSOM_SERVER_LIST_KIND) continue;
    if (options.expectedPubkey && event.pubkey !== options.expectedPubkey) continue;
    if (!isNewerReplaceableEvent(event, latest)) continue;
    const urls = parseAuthorBlossomServerListEvent(event, options);
    if (urls === null) continue;
    latest = {
      createdAt: typeof event.created_at === 'number' && Number.isFinite(event.created_at) ? event.created_at : 0,
      id: typeof event.id === 'string' ? event.id : '',
      urls,
    };
  }
  return latest ? latest.urls : [];
}

/**
 * Append read-only author Blossom servers after the viewer's configured servers without
 * mutating or overriding any server the viewer explicitly configured.
 */
export function mergeBlossomServersWithAuthorReadServers<T extends BlossomServerConfigLike>(
  configuredServers: readonly T[],
  authorReadUrls: readonly string[],
): T[] {
  const merged: T[] = configuredServers.map(server => ({ ...server }));
  if (authorReadUrls.length === 0) return merged;

  const seen = new Set<string>();
  for (const server of configuredServers) {
    const normalized = normalizeServerUrl(server.url);
    if (normalized) seen.add(normalized);
  }

  for (const rawUrl of authorReadUrls) {
    const normalized = normalizeServerUrl(rawUrl);
    if (!normalized || seen.has(normalized)) continue;
    seen.add(normalized);
    merged.push({
      url: normalized,
      read: true,
      write: false,
    } as T);
  }

  return merged;
}

export interface MergeOwnBlossomServersOptions {
  /**
   * When an own kind 10063 server already exists in configuredServers with `write: false`
   * (e.g. a default read-only mirror like blossom.primal.net), promote it to `write: true`.
   * Defaults to true.
   */
  promoteExistingToWrite?: boolean;
}

/**
 * Merge locally configured Blossom servers with the signed-in user's own BUD-03 (kind 10063)
 * servers so writes fan out to both local defaults and the user's published Blossom servers.
 */
export function mergeBlossomServersWithOwnServers<T extends BlossomServerConfigLike>(
  configuredServers: readonly T[],
  ownServerUrls: readonly string[],
  options: MergeOwnBlossomServersOptions = {},
): T[] {
  const merged: T[] = configuredServers.map(server => ({ ...server }));
  if (ownServerUrls.length === 0) return merged;

  const promoteExistingToWrite = options.promoteExistingToWrite !== false;
  const indexByNormalized = new Map<string, number>();
  for (let i = 0; i < merged.length; i++) {
    const normalized = normalizeServerUrl(merged[i].url);
    if (normalized && !indexByNormalized.has(normalized)) {
      indexByNormalized.set(normalized, i);
    }
  }

  for (const rawUrl of ownServerUrls) {
    const normalized = normalizeServerUrl(rawUrl);
    if (!normalized) continue;
    const existingIndex = indexByNormalized.get(normalized);
    if (existingIndex !== undefined) {
      if (promoteExistingToWrite && !merged[existingIndex].write) {
        merged[existingIndex] = { ...merged[existingIndex], write: true };
      }
      continue;
    }
    indexByNormalized.set(normalized, merged.length);
    merged.push({
      url: normalized,
      read: true,
      write: true,
    } as T);
  }

  return merged;
}

export interface MergeBlossomServersForPublishOptions extends SanitizeAuthorBlossomUrlOptions {
  /** Replace existing servers instead of preserving them. Defaults to false (merge-safe). */
  replace?: boolean;
}

export interface BuildBlossomServerListEventOptions extends SanitizeAuthorBlossomUrlOptions {
  createdAt?: number;
  latestExistingCreatedAt?: number;
}

export interface BlossomServerListEventTemplate {
  kind: typeof BLOSSOM_SERVER_LIST_KIND;
  created_at: number;
  tags: string[][];
  content: string;
}

/**
 * Merge Blossom server URLs for publishing a BUD-03 kind 10063 replaceable event.
 * Sanitizes every URL (public HTTPS only by default) and preserves existing servers unless `replace: true`.
 */
export function mergeBlossomServersForPublish(
  existingUrls: readonly string[],
  additions: readonly string[],
  options: MergeBlossomServersForPublishOptions = {},
): string[] {
  const merged: string[] = [];
  const seen = new Set<string>();

  if (!options.replace) {
    for (const raw of existingUrls) {
      const sanitized = sanitizeAuthorBlossomServerUrl(raw, options);
      if (sanitized && !seen.has(sanitized)) {
        seen.add(sanitized);
        merged.push(sanitized);
      }
    }
  }

  for (const raw of additions) {
    const sanitized = sanitizeAuthorBlossomServerUrl(raw, options);
    if (sanitized && !seen.has(sanitized)) {
      seen.add(sanitized);
      merged.push(sanitized);
    }
  }

  return merged;
}

/**
 * Build an unsigned BUD-03 kind 10063 event template with sanitized `server` tags
 * and a strictly monotonic timestamp relative to any known existing event.
 */
export function buildBlossomServerListEventTemplate(
  servers: readonly string[],
  options: BuildBlossomServerListEventOptions = {},
): BlossomServerListEventTemplate {
  const sanitized = mergeBlossomServersForPublish([], servers, {
    replace: true,
    allowLoopbackHttp: options.allowLoopbackHttp,
  });
  const now = options.createdAt ?? Math.floor(Date.now() / 1000);
  const latestExisting = options.latestExistingCreatedAt;
  const created_at = latestExisting !== undefined && latestExisting >= now
    ? latestExisting + 1
    : now;

  return {
    kind: BLOSSOM_SERVER_LIST_KIND,
    created_at,
    tags: [
      ['alt', 'File servers used by the user'],
      ...sanitized.map(url => ['server', url]),
    ],
    content: '',
  };
}
