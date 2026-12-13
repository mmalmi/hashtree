import type { CID } from '@hashtree/core';
import { LRUCache } from './lruCache.js';
import { readGitObject } from './packs.js';
import { oidByteLengthForSha } from './refs.js';
import type { GitTreeReader } from './types.js';

const textDecoder = new TextDecoder();
const HEX = Array.from({ length: 256 }, (_, byte) => byte.toString(16).padStart(2, '0'));

export function parseGitTree(
  content: Uint8Array,
  hashLen: 20 | 32 = 20,
): Array<{ mode: string; name: string; hash: string }> {
  const entries: Array<{ mode: string; name: string; hash: string }> = [];
  let pos = 0;

  while (pos < content.length) {
    let spacePos = pos;
    while (spacePos < content.length && content[spacePos] !== 0x20) spacePos++;
    if (spacePos >= content.length) break;
    const mode = textDecoder.decode(content.subarray(pos, spacePos));

    let nullPos = spacePos + 1;
    while (nullPos < content.length && content[nullPos] !== 0) nullPos++;
    if (nullPos >= content.length) break;
    const name = textDecoder.decode(content.subarray(spacePos + 1, nullPos));

    const hashStart = nullPos + 1;
    const hashEnd = Math.min(hashStart + hashLen, content.length);
    let hash = '';
    for (let i = hashStart; i < hashEnd; i++) hash += HEX[content[i]];

    entries.push({ mode, name, hash });
    pos = hashStart + hashLen;
  }

  return entries;
}

export type TreeEntriesMap = Map<string, { hash: string; mode: string }>;
const treeEntriesCache = new LRUCache<string, TreeEntriesMap>(512);
const treeEntriesPendingCache = new Map<string, Promise<TreeEntriesMap>>();

export async function readTreeEntries(
  tree: GitTreeReader,
  gitDirCid: CID,
  treeSha: string,
): Promise<TreeEntriesMap> {
  const normalized = treeSha.toLowerCase();
  const cached = treeEntriesCache.get(normalized);
  if (cached) {
    return cached;
  }

  const pending = treeEntriesPendingCache.get(normalized);
  if (pending) {
    return pending;
  }

  const loadPromise = (async () => {
    const obj = await readGitObject(tree, gitDirCid, normalized);
    if (!obj || obj.type !== 'tree') {
      throw new Error('Git tree unavailable');
    }

    const hashLen = oidByteLengthForSha(normalized);
    const entries = new Map<string, { hash: string; mode: string }>();
    for (const entry of parseGitTree(obj.content, hashLen)) {
      entries.set(entry.name, { hash: entry.hash, mode: entry.mode });
    }
    treeEntriesCache.set(normalized, entries);
    return entries;
  })();

  treeEntriesPendingCache.set(normalized, loadPromise);

  try {
    return await loadPromise;
  } finally {
    treeEntriesPendingCache.delete(normalized);
  }
}

export function getTreeEntriesMap(
  tree: GitTreeReader,
  gitDirCid: CID,
  treeSha: string,
): Promise<TreeEntriesMap> {
  return readTreeEntries(tree, gitDirCid, treeSha).catch(() => new Map());
}

export async function getTreeEntryAtPath(
  tree: GitTreeReader,
  gitDirCid: CID,
  treeSha: string,
  path: string,
): Promise<{ hash: string; mode: string } | null> {
  let entry = { hash: treeSha, mode: '40000' };
  if (!path) return entry;
  for (const part of path.split('/')) {
    if (entry.mode !== '40000' && entry.mode !== '040000') return null;
    const entries = await readTreeEntries(tree, gitDirCid, entry.hash);
    const child = entries.get(part);
    if (!child) return null;
    entry = child;
  }
  return entry;
}
