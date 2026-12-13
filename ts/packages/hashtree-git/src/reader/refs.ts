import { LinkType, type CID } from '@hashtree/core';
import type { GitObjectFormat, GitTreeReader, PackedRefEntry } from './types.js';

const FULL_OID_RE = /^(?:[0-9a-f]{40}|[0-9a-f]{64})$/i;

export function isFullSha(value: string): boolean {
  return FULL_OID_RE.test(value);
}

export function normalizeSha(value: string): string | null {
  return isFullSha(value) ? value.toLowerCase() : null;
}

export function oidByteLengthForSha(sha: string): 20 | 32 {
  return sha.length === 64 ? 32 : 20;
}

export function oidByteLengthForFormat(format: GitObjectFormat): 20 | 32 {
  return format === 'sha256' ? 32 : 20;
}

/**
 * Parse `extensions.objectformat` from `.git/config` text.
 * Defaults to `'sha1'` when absent.
 */
export function parseGitConfigObjectFormat(configText: string): GitObjectFormat {
  let inExtensions = false;
  let found: GitObjectFormat | null = null;

  for (const rawLine of configText.split(/\r?\n/)) {
    const line = rawLine.trim();
    if (!line || line.startsWith('#') || line.startsWith(';')) continue;
    if (line.startsWith('[') && line.endsWith(']')) {
      inExtensions = line.slice(1, -1).trim().toLowerCase() === 'extensions';
      continue;
    }
    if (!inExtensions) continue;
    const eq = line.indexOf('=');
    if (eq < 0) continue;
    const key = line.slice(0, eq).trim().toLowerCase();
    if (key !== 'objectformat') continue;
    const rawValue = line
      .slice(eq + 1)
      .split(/[#;]/, 1)[0]
      .trim()
      .replace(/^"|"$/g, '')
      .toLowerCase();
    if (rawValue === 'sha256') found = 'sha256';
    else if (rawValue === 'sha1') found = 'sha1';
  }

  return found ?? 'sha1';
}

/**
 * Detect whether a hashtree `.git` directory uses SHA-1 or SHA-256 object IDs.
 */
export async function detectGitObjectFormat(
  tree: GitTreeReader,
  gitDirCid: CID,
): Promise<GitObjectFormat> {
  try {
    const configResult = await tree.resolvePath(gitDirCid, 'config');
    if (configResult && configResult.type !== LinkType.Dir) {
      const configData = await tree.readFile(configResult.cid);
      if (configData) {
        const format = parseGitConfigObjectFormat(new TextDecoder().decode(configData));
        if (format === 'sha256') return 'sha256';
      }
    }
  } catch {
    // Fall back to ref inspection.
  }

  const looseHeads = await collectLooseRefs(tree, gitDirCid, 'refs/heads');
  for (const sha of looseHeads.values()) {
    if (sha.length === 64) return 'sha256';
  }
  const packedRefs = await readPackedRefs(tree, gitDirCid);
  for (const entry of packedRefs.values()) {
    if (entry.sha.length === 64) return 'sha256';
  }
  return 'sha1';
}

export function parsePackedRefs(content: string): Map<string, PackedRefEntry> {
  const refs = new Map<string, PackedRefEntry>();
  let lastRef: string | null = null;

  for (const rawLine of content.split('\n')) {
    const line = rawLine.trim();
    if (!line || line.startsWith('#')) continue;

    if (line.startsWith('^')) {
      if (!lastRef) continue;
      const peeled = normalizeSha(line.slice(1));
      if (!peeled) continue;
      const current = refs.get(lastRef);
      if (current) {
        refs.set(lastRef, { ...current, peeled });
      }
      continue;
    }

    const [shaValue, refPath] = line.split(/\s+/, 2);
    const sha = normalizeSha(shaValue ?? '');
    if (!sha || !refPath) {
      lastRef = null;
      continue;
    }

    refs.set(refPath, { sha });
    lastRef = refPath;
  }

  return refs;
}

export async function readPackedRefs(
  tree: GitTreeReader,
  gitDirCid: CID,
): Promise<Map<string, PackedRefEntry>> {
  try {
    const packedRefsResult = await tree.resolvePath(gitDirCid, 'packed-refs');
    if (!packedRefsResult || packedRefsResult.type === LinkType.Dir) {
      return new Map();
    }

    const packedRefsData = await tree.readFile(packedRefsResult.cid);
    if (!packedRefsData) {
      return new Map();
    }

    return parsePackedRefs(new TextDecoder().decode(packedRefsData));
  } catch {
    return new Map();
  }
}

export async function readRefSha(
  tree: GitTreeReader,
  gitDirCid: CID,
  refPath: string,
): Promise<string | null> {
  try {
    const refResult = await tree.resolvePath(gitDirCid, refPath);
    if (!refResult || refResult.type === LinkType.Dir) {
      return null;
    }

    const refData = await tree.readFile(refResult.cid);
    if (!refData) {
      return null;
    }

    return normalizeSha(new TextDecoder().decode(refData).trim());
  } catch {
    return null;
  }
}

export async function collectLooseRefNames(
  tree: GitTreeReader,
  gitDirCid: CID,
  refRoot: string,
): Promise<Set<string>> {
  const names = new Set<string>();

  try {
    const refRootResult = await tree.resolvePath(gitDirCid, refRoot);
    if (!refRootResult || refRootResult.type !== LinkType.Dir) {
      return names;
    }

    const walk = async (dirCid: CID, prefix: string): Promise<void> => {
      const entries = await tree.listDirectory(dirCid);
      await Promise.all(
        entries.map(async (entry) => {
          const refName = prefix ? `${prefix}/${entry.name}` : entry.name;
          if (entry.type === LinkType.Dir) {
            await walk(entry.cid, refName);
          } else {
            names.add(refName);
          }
        }),
      );
    };

    await walk(refRootResult.cid, '');
  } catch {
    return names;
  }

  return names;
}

export async function collectLooseRefs(
  tree: GitTreeReader,
  gitDirCid: CID,
  refRoot: string,
): Promise<Map<string, string>> {
  const refs = new Map<string, string>();

  try {
    const refRootResult = await tree.resolvePath(gitDirCid, refRoot);
    if (!refRootResult || refRootResult.type !== LinkType.Dir) {
      return refs;
    }

    const walk = async (dirCid: CID, prefix: string): Promise<void> => {
      const entries = await tree.listDirectory(dirCid);
      const sortedEntries = [...entries].sort((a, b) => a.name.localeCompare(b.name));

      for (const entry of sortedEntries) {
        const refName = prefix ? `${prefix}/${entry.name}` : entry.name;
        if (entry.type === LinkType.Dir) {
          await walk(entry.cid, refName);
          continue;
        }

        const sha = await readRefSha(tree, dirCid, entry.name);
        if (sha) {
          refs.set(refName, sha);
        }
      }
    };

    await walk(refRootResult.cid, '');
  } catch {
    return refs;
  }

  return refs;
}

/**
 * Sort branch names for display in dropdowns and branch lists:
 * primary default branches (`main`/`master`) first, then `currentBranch` if
 * different, then common integration branches (`develop`/`dev`), then A–Z.
 */
export function sortBranchesForDisplay(
  branches: readonly string[],
  currentBranch?: string | null,
): string[] {
  const unique = Array.from(new Set(branches));
  const rank = (name: string): number => {
    if (name === 'main' && currentBranch === 'master') return 1;
    if (name === 'master' && currentBranch === 'master') return 0;
    if (name === 'main') return 0;
    if (name === 'master') return 1;
    if (currentBranch && name === currentBranch) return 2;
    if (name === 'develop') return 3;
    if (name === 'dev') return 4;
    return 5;
  };
  return unique.sort((a, b) => rank(a) - rank(b) || a.localeCompare(b));
}
