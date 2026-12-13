import { LinkType, type CID } from '@hashtree/core';
import { getCommitInfo, resolveRevisionToCommit } from './history.js';
import { getParsedCommitFromSha } from './objects.js';
import { readGitObject } from './packs.js';
import { oidByteLengthForSha } from './refs.js';
import { getTreeEntryAtPath, parseGitTree, readTreeEntries } from './trees.js';
import type { CommitTreeEntry, DiffEntry, GitTreeReader } from './types.js';

const MAX_ANCESTOR_WALK = 5000;

function isTreeMode(mode: string): boolean {
  return mode === '40000' || mode === '040000';
}

export async function collectTreeFiles(
  tree: GitTreeReader,
  gitDirCid: CID,
  treeSha: string,
  prefix: string,
  status: 'added' | 'deleted',
  result: DiffEntry[],
): Promise<void> {
  const entries = await readTreeEntries(tree, gitDirCid, treeSha);
  const subdirs: Array<{ hash: string; path: string }> = [];

  for (const [name, entry] of entries) {
    const path = prefix ? `${prefix}/${name}` : name;
    if (isTreeMode(entry.mode)) {
      subdirs.push({ hash: entry.hash, path });
    } else if (status === 'added') {
      result.push({ path, status, newHash: entry.hash, newMode: entry.mode });
    } else {
      result.push({ path, status, oldHash: entry.hash, oldMode: entry.mode });
    }
  }

  if (subdirs.length > 0) {
    await Promise.all(
      subdirs.map(sub => collectTreeFiles(tree, gitDirCid, sub.hash, sub.path, status, result)),
    );
  }
}

export async function diffTreeObjects(
  tree: GitTreeReader,
  gitDirCid: CID,
  fromTreeSha: string,
  toTreeSha: string,
  prefix: string,
  result: DiffEntry[],
): Promise<void> {
  if (fromTreeSha === toTreeSha) return;

  const [fromEntries, toEntries] = await Promise.all([
    readTreeEntries(tree, gitDirCid, fromTreeSha),
    readTreeEntries(tree, gitDirCid, toTreeSha),
  ]);

  const names = new Set([...fromEntries.keys(), ...toEntries.keys()]);
  const tasks: Promise<void>[] = [];

  for (const name of names) {
    const fromEntry = fromEntries.get(name);
    const toEntry = toEntries.get(name);
    const path = prefix ? `${prefix}/${name}` : name;

    if (!fromEntry && toEntry) {
      if (isTreeMode(toEntry.mode)) {
        tasks.push(collectTreeFiles(tree, gitDirCid, toEntry.hash, path, 'added', result));
      } else {
        result.push({ path, status: 'added', newHash: toEntry.hash, newMode: toEntry.mode });
      }
      continue;
    }

    if (fromEntry && !toEntry) {
      if (isTreeMode(fromEntry.mode)) {
        tasks.push(collectTreeFiles(tree, gitDirCid, fromEntry.hash, path, 'deleted', result));
      } else {
        result.push({ path, status: 'deleted', oldHash: fromEntry.hash, oldMode: fromEntry.mode });
      }
      continue;
    }

    if (!fromEntry || !toEntry) continue;
    if (fromEntry.hash === toEntry.hash && fromEntry.mode === toEntry.mode) continue;

    if (isTreeMode(fromEntry.mode) && isTreeMode(toEntry.mode)) {
      tasks.push(diffTreeObjects(tree, gitDirCid, fromEntry.hash, toEntry.hash, path, result));
      continue;
    }

    if (isTreeMode(fromEntry.mode)) {
      tasks.push(collectTreeFiles(tree, gitDirCid, fromEntry.hash, path, 'deleted', result));
      result.push({ path, status: 'added', newHash: toEntry.hash, newMode: toEntry.mode });
      continue;
    }

    if (isTreeMode(toEntry.mode)) {
      result.push({ path, status: 'deleted', oldHash: fromEntry.hash, oldMode: fromEntry.mode });
      tasks.push(collectTreeFiles(tree, gitDirCid, toEntry.hash, path, 'added', result));
      continue;
    }

    result.push({
      path,
      status: 'modified',
      oldHash: fromEntry.hash,
      newHash: toEntry.hash,
      oldMode: fromEntry.mode,
      newMode: toEntry.mode,
    });
  }

  if (tasks.length > 0) await Promise.all(tasks);
}

async function resolveGitDir(tree: GitTreeReader, rootCid: CID): Promise<CID | null> {
  const gitDirResult = await tree.resolvePath(rootCid, '.git');
  return gitDirResult?.type === LinkType.Dir ? gitDirResult.cid : null;
}

export async function isAncestorWithGitDir(
  tree: GitTreeReader,
  gitDirCid: CID,
  ancestorSha: string,
  descendantSha: string,
): Promise<boolean> {
  const target = ancestorSha.toLowerCase();
  const start = descendantSha.toLowerCase();
  if (target === start) return true;

  const visited = new Set<string>([start]);
  const queue = [start];

  while (queue.length > 0 && visited.size < MAX_ANCESTOR_WALK) {
    const batch = queue.splice(0, 16);
    const parsed = await Promise.all(batch.map(sha => getParsedCommitFromSha(tree, gitDirCid, sha)));
    for (const commit of parsed) {
      if (!commit) continue;
      for (const parent of commit.parents) {
        const normalized = parent.toLowerCase();
        if (normalized === target) return true;
        if (!visited.has(normalized)) {
          visited.add(normalized);
          queue.push(normalized);
        }
      }
    }
  }
  return false;
}

export async function isAncestorCommit(
  tree: GitTreeReader,
  rootCid: CID,
  ancestorSha: string,
  descendantSha: string,
): Promise<boolean> {
  const gitDirCid = await resolveGitDir(tree, rootCid);
  return gitDirCid ? isAncestorWithGitDir(tree, gitDirCid, ancestorSha, descendantSha) : false;
}

export async function diffCommitShas(
  tree: GitTreeReader,
  gitDirCid: CID,
  fromSha: string,
  toSha: string,
): Promise<DiffEntry[]> {
  const [fromParsed, toParsed] = await Promise.all([
    getParsedCommitFromSha(tree, gitDirCid, fromSha),
    getParsedCommitFromSha(tree, gitDirCid, toSha),
  ]);
  if (!fromParsed || !toParsed) throw new Error('Git commit unavailable');
  const result: DiffEntry[] = [];
  await diffTreeObjects(tree, gitDirCid, fromParsed.tree, toParsed.tree, '', result);
  result.sort((a, b) => a.path.localeCompare(b.path));
  return result;
}

export async function getCommitDiffEntries(
  tree: GitTreeReader,
  rootCid: CID,
  ref: string,
): Promise<DiffEntry[]> {
  const gitDirCid = await resolveGitDir(tree, rootCid);
  const commit = gitDirCid ? await getCommitInfo(tree, rootCid, ref) : null;
  if (!gitDirCid || !commit) return [];
  if (!commit.parent[0]) {
    const result: DiffEntry[] = [];
    await collectTreeFiles(tree, gitDirCid, commit.tree, '', 'added', result);
    result.sort((a, b) => a.path.localeCompare(b.path));
    return result;
  }
  return diffCommitShas(tree, gitDirCid, commit.parent[0], commit.oid);
}

export async function getGitDiff(
  tree: GitTreeReader,
  rootCid: CID,
  fromCommit: string,
  toCommit: string,
): Promise<DiffEntry[]> {
  const gitDirCid = await resolveGitDir(tree, rootCid);
  if (!gitDirCid) return [];

  try {
    const [fromSha, toSha] = await Promise.all([
      resolveRevisionToCommit(tree, rootCid, fromCommit),
      resolveRevisionToCommit(tree, rootCid, toCommit),
    ]);
    if (!fromSha || !toSha) return [];
    return await diffCommitShas(tree, gitDirCid, fromSha, toSha);
  } catch {
    return [];
  }
}

export async function getFileAtCommit(
  tree: GitTreeReader,
  rootCid: CID,
  commitSha: string,
  filePath: string,
): Promise<Uint8Array | null> {
  const gitDirCid = await resolveGitDir(tree, rootCid);
  if (!gitDirCid) return null;

  try {
    const resolvedSha = await resolveRevisionToCommit(tree, rootCid, commitSha);
    if (!resolvedSha) return null;

    const commit = await getParsedCommitFromSha(tree, gitDirCid, resolvedSha);
    if (!commit) return null;

    const entry = await getTreeEntryAtPath(tree, gitDirCid, commit.tree, filePath);
    if (!entry || isTreeMode(entry.mode)) return null;

    const blobObj = await readGitObject(tree, gitDirCid, entry.hash);
    if (!blobObj || blobObj.type !== 'blob') return null;
    return blobObj.content;
  } catch {
    return null;
  }
}

async function collectCommitTreeEntries(
  tree: GitTreeReader,
  gitDirCid: CID,
  treeSha: string,
  prefix: string,
  entries: CommitTreeEntry[],
): Promise<void> {
  const treeObj = await readGitObject(tree, gitDirCid, treeSha);
  if (!treeObj || treeObj.type !== 'tree') return;

  const hashLen = oidByteLengthForSha(treeSha);
  for (const entry of parseGitTree(treeObj.content, hashLen)) {
    const entryPath = prefix ? `${prefix}/${entry.name}` : entry.name;

    if (isTreeMode(entry.mode)) {
      entries.push({ name: entryPath, data: new Uint8Array(0), isDir: true });
      await collectCommitTreeEntries(tree, gitDirCid, entry.hash, entryPath, entries);
      continue;
    }

    const blobObj = await readGitObject(tree, gitDirCid, entry.hash);
    if (!blobObj || blobObj.type !== 'blob') continue;
    entries.push({ name: entryPath, data: blobObj.content, isDir: false });
  }
}

export async function getCommitTreeEntries(
  tree: GitTreeReader,
  rootCid: CID,
  ref: string,
): Promise<CommitTreeEntry[]> {
  const gitDirCid = await resolveGitDir(tree, rootCid);
  if (!gitDirCid) return [];

  const resolvedSha = await resolveRevisionToCommit(tree, rootCid, ref);
  if (!resolvedSha) return [];

  const commit = await getParsedCommitFromSha(tree, gitDirCid, resolvedSha);
  if (!commit) return [];

  const entries: CommitTreeEntry[] = [];
  await collectCommitTreeEntries(tree, gitDirCid, commit.tree, '', entries);
  return entries;
}
