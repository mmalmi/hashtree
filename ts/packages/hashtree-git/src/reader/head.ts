import { LinkType, type CID } from '@hashtree/core';
import { LRUCache } from './lruCache.js';
import { gitDirCacheKey } from './packs.js';
import { collectLooseRefs, isFullSha, readPackedRefs, readRefSha } from './refs.js';
import type { GitTreeReader } from './types.js';

const heads = new LRUCache<string, Promise<string | null>>(32);

export async function readGitHead(tree: GitTreeReader, rootCid: CID): Promise<string | null> {
  const key = gitDirCacheKey(rootCid);
  const cached = heads.get(key);
  if (cached) return cached;
  let usedFallback = false;
  const pending = readHeadInternal(tree, rootCid, () => {
    usedFallback = true;
  });
  heads.set(key, pending);
  try {
    const head = await pending;
    if ((!head || usedFallback) && heads.get(key) === pending) heads.delete(key);
    return head;
  } catch (error) {
    if (heads.get(key) === pending) heads.delete(key);
    throw error;
  }
}

async function readHeadInternal(
  tree: GitTreeReader,
  rootCid: CID,
  onFallback: () => void,
): Promise<string | null> {
  const gitDirResult = await tree.resolvePath(rootCid, '.git');
  if (!gitDirResult || gitDirResult.type !== LinkType.Dir) {
    return null;
  }

  const fallbackHead = async (): Promise<string | null> => {
    onFallback();
    for (const branch of ['main', 'master']) {
      const sha = await readRefSha(tree, gitDirResult.cid, `refs/heads/${branch}`);
      if (sha) return sha;
    }

    const looseHeads = await collectLooseRefs(tree, gitDirResult.cid, 'refs/heads');
    for (const name of Array.from(looseHeads.keys()).sort()) {
      const sha = looseHeads.get(name);
      if (sha) return sha;
    }

    const packedRefs = await readPackedRefs(tree, gitDirResult.cid);
    for (const ref of ['refs/heads/main', 'refs/heads/master']) {
      const entry = packedRefs.get(ref);
      if (entry?.sha) return entry.sha;
    }
    for (const [ref, entry] of packedRefs.entries()) {
      if (ref.startsWith('refs/heads/') && entry.sha) return entry.sha;
    }

    return null;
  };

  try {
    const headResult = await tree.resolvePath(gitDirResult.cid, 'HEAD');
    if (!headResult || headResult.type === LinkType.Dir) {
      return await fallbackHead();
    }

    const headData = await tree.readFile(headResult.cid);
    if (!headData) {
      return await fallbackHead();
    }

    const headContent = new TextDecoder().decode(headData).trim();
    if (isFullSha(headContent)) {
      return headContent.toLowerCase();
    }

    const refMatch = headContent.match(/^ref: (.+)$/);
    if (!refMatch) {
      return await fallbackHead();
    }

    const refPath = refMatch[1];
    const sha = await readRefSha(tree, gitDirResult.cid, refPath);
    if (sha) return sha;

    const packedRefs = await readPackedRefs(tree, gitDirResult.cid);
    const packedSha = packedRefs.get(refPath)?.sha ?? null;
    if (packedSha) return packedSha;

    return await fallbackHead();
  } catch {
    return await fallbackHead();
  }
}
