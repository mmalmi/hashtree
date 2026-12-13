import { LinkType, type CID } from '@hashtree/core';
import { loadCommitGraph, type CommitGraph } from './commitGraph.js';
import { readGitHead } from './head.js';
import {
  getParsedCommitFromSha,
  peelObjectToCommit,
  resolveNamedRefToCommit,
} from './objects.js';
import { gitDirCacheKey } from './packs.js';
import { collectLooseRefNames, isFullSha, readPackedRefs, readRefSha } from './refs.js';
import type {
  CommitDetails,
  CommitInfo,
  GitBranchNamesResult,
  GitRefNamesResult,
  GitRefsResult,
  GitTreeReader,
} from './types.js';

export interface ReadGitRefsOptions {
  resolveRevisionToCommit?: (rootCid: CID, revision: string) => Promise<string | null>;
  onCurrentBranch?: (branch: string) => void;
  onBranches?: (refs: GitBranchNamesResult) => void;
  onRefNames?: (refs: GitRefNamesResult) => void;
}

function sortedRefNames(values: Iterable<string>): string[] {
  return Array.from(new Set(values)).sort((a, b) => a.localeCompare(b));
}

const TAG_RESOLUTION_CONCURRENCY = 4;

/**
 * Read branches, current branch, tags, and peeled tag->commit map from a
 * hashtree-stored `.git` directory without wasm-git.
 */
export async function readGitRefs(
  tree: GitTreeReader,
  rootCid: CID,
  options: ReadGitRefsOptions = {},
): Promise<GitRefsResult> {
  const customResolveCommit = options.resolveRevisionToCommit;

  const gitDirResult = await tree.resolvePath(rootCid, '.git');
  if (!gitDirResult || gitDirResult.type !== LinkType.Dir) {
    return { branches: [], currentBranch: null, tags: [], tagsByCommit: {} };
  }

  let currentBranch: string | null = null;
  let headIsDetached = false;
  try {
    const headResult = await tree.resolvePath(gitDirResult.cid, 'HEAD');
    if (headResult && headResult.type !== LinkType.Dir) {
      const headData = await tree.readFile(headResult.cid);
      if (headData) {
        const headContent = new TextDecoder().decode(headData).trim();
        const refMatch = headContent.match(/^ref: refs\/heads\/(\S+)/);
        if (refMatch) {
          currentBranch = refMatch[1];
        } else if (isFullSha(headContent)) {
          headIsDetached = true;
        }
      }
    }
  } catch {
    // HEAD missing or unreadable
  }

  if (currentBranch) {
    options.onCurrentBranch?.(currentBranch);
  }

  const looseTagsPromise = collectLooseRefNames(tree, gitDirResult.cid, 'refs/tags');
  const [looseHeads, packedRefs] = await Promise.all([
    collectLooseRefNames(tree, gitDirResult.cid, 'refs/heads'),
    readPackedRefs(tree, gitDirResult.cid),
  ]);

  const branches = sortedRefNames([
    ...looseHeads.keys(),
    ...Array.from(packedRefs.keys())
      .filter(refPath => refPath.startsWith('refs/heads/'))
      .map(refPath => refPath.slice('refs/heads/'.length)),
  ]);

  if (!currentBranch && !headIsDetached && branches.length > 0) {
    if (branches.includes('main')) {
      currentBranch = 'main';
    } else if (branches.includes('master')) {
      currentBranch = 'master';
    } else {
      currentBranch = branches[0];
    }
  }

  options.onBranches?.({ branches, currentBranch });

  const looseTags = await looseTagsPromise;
  const tags = sortedRefNames([
    ...looseTags.keys(),
    ...Array.from(packedRefs.keys())
      .filter(refPath => refPath.startsWith('refs/tags/'))
      .map(refPath => refPath.slice('refs/tags/'.length)),
  ]);

  options.onRefNames?.({ branches, currentBranch, tags });

  const tagsByCommit: Record<string, string[]> = {};
  let nextTagIndex = 0;
  const resolveNextTag = async (): Promise<void> => {
    while (nextTagIndex < tags.length) {
      const tag = tags[nextTagIndex++];
      const refPath = `refs/tags/${tag}`;
      const packed = packedRefs.get(refPath);

      let commitSha: string | null = null;
      try {
        if (packed?.peeled && !looseTags.has(tag)) {
          commitSha = packed.peeled;
        } else if (customResolveCommit) {
          commitSha = await customResolveCommit(rootCid, refPath);
        } else {
          const targetSha = looseTags.has(tag)
            ? (await readRefSha(tree, gitDirResult.cid, refPath)) ?? packed?.sha ?? null
            : packed?.sha ?? null;
          if (targetSha) {
            commitSha = await peelObjectToCommit(tree, gitDirResult.cid, targetSha);
          }
        }
      } catch {
        // Ignore single tag failure
      }
      if (!commitSha) continue;
      tagsByCommit[commitSha] ??= [];
      tagsByCommit[commitSha].push(tag);
    }
  };

  await Promise.all(
    Array.from({ length: Math.min(TAG_RESOLUTION_CONCURRENCY, tags.length) }, () => resolveNextTag()),
  );

  return { branches, currentBranch, tags, tagsByCommit };
}

export async function resolveRevisionToCommit(
  tree: GitTreeReader,
  rootCid: CID,
  ref: string,
): Promise<string | null> {
  if (ref === 'HEAD') {
    return readGitHead(tree, rootCid);
  }

  if (isFullSha(ref)) {
    return ref.toLowerCase();
  }

  const gitDirResult = await tree.resolvePath(rootCid, '.git');
  if (!gitDirResult || gitDirResult.type !== LinkType.Dir) {
    return null;
  }

  const resolvedRef = await resolveNamedRefToCommit(tree, gitDirResult.cid, rootCid, ref);
  if (resolvedRef) {
    return resolvedRef;
  }

  if (/^[0-9a-f]{4,63}$/i.test(ref)) {
    const commits = await getGitLog(tree, rootCid, { depth: 1000 });
    const match = commits.find(commit => commit.oid.startsWith(ref.toLowerCase()));
    return match?.oid ?? null;
  }

  return null;
}

export async function getCommitInfo(
  tree: GitTreeReader,
  rootCid: CID,
  ref: string,
): Promise<CommitDetails | null> {
  const gitDirResult = await tree.resolvePath(rootCid, '.git');
  if (!gitDirResult || gitDirResult.type !== LinkType.Dir) {
    return null;
  }

  const sha = await resolveRevisionToCommit(tree, rootCid, ref);
  if (!sha) return null;

  const parsed = await getParsedCommitFromSha(tree, gitDirResult.cid, sha);
  if (!parsed) return null;

  return {
    oid: sha,
    message: parsed.message,
    author: parsed.author,
    email: parsed.email,
    timestamp: parsed.timestamp,
    parent: parsed.parents,
    tree: parsed.tree,
  };
}

export async function getRootCommit(tree: GitTreeReader, rootCid: CID): Promise<string | null> {
  const gitDirResult = await tree.resolvePath(rootCid, '.git');
  if (!gitDirResult || gitDirResult.type !== LinkType.Dir) {
    return null;
  }

  let currentSha = await readGitHead(tree, rootCid);
  if (!currentSha) return null;

  const graph = await loadCommitGraph(tree, gitDirResult.cid);
  const visited = new Set<string>();
  while (currentSha && !visited.has(currentSha)) {
    visited.add(currentSha);

    if (graph) {
      let idx = graph.findIndex(currentSha);
      if (idx >= 0) {
        const seenGraph = new Uint8Array(graph.totalCommits);
        while (idx >= 0 && !seenGraph[idx]) {
          seenGraph[idx] = 1;
          const parents = graph.getParents(idx);
          if (parents.length === 0) {
            return graph.getOidHex(idx);
          }
          idx = parents[0];
        }
        return null;
      }
    }

    const parsed = await getParsedCommitFromSha(tree, gitDirResult.cid, currentSha);
    if (!parsed) return null;
    if (parsed.parents.length === 0) return currentSha;
    currentSha = parsed.parents[0] || null;
  }

  return null;
}

async function selectLogOidsFromGraph(
  tree: GitTreeReader,
  gitDirCid: CID,
  graph: CommitGraph,
  headSha: string,
  depth: number,
): Promise<string[] | null> {
  type Node = { oid: string; time: number; graphIdx: number; parents?: string[] };
  const visitedOids = new Set<string>();
  const visitedGraph = new Uint8Array(graph.totalCommits);
  const frontier: Node[] = [];
  const selected: string[] = [];

  const enqueue = async (oid: string): Promise<boolean> => {
    const graphIdx = graph.findIndex(oid);
    if (graphIdx >= 0) {
      if (visitedGraph[graphIdx]) return true;
      visitedGraph[graphIdx] = 1;
      frontier.push({ oid, time: graph.getCommitTime(graphIdx), graphIdx });
      return true;
    }
    if (visitedOids.has(oid)) return true;
    visitedOids.add(oid);
    const parsed = await getParsedCommitFromSha(tree, gitDirCid, oid);
    if (!parsed) return false;
    frontier.push({ oid, time: parsed.timestamp, graphIdx: -1, parents: parsed.parents });
    return true;
  };

  if (!(await enqueue(headSha))) return null;

  while (frontier.length > 0 && selected.length < depth) {
    let bestPos = 0;
    for (let i = 1; i < frontier.length; i++) {
      if (frontier[i].time > frontier[bestPos].time) bestPos = i;
    }
    const [current] = frontier.splice(bestPos, 1);
    selected.push(current.oid);

    if (current.graphIdx >= 0) {
      for (const parentIdx of graph.getParents(current.graphIdx)) {
        if (!visitedGraph[parentIdx]) {
          visitedGraph[parentIdx] = 1;
          frontier.push({
            oid: graph.getOidHex(parentIdx),
            time: graph.getCommitTime(parentIdx),
            graphIdx: parentIdx,
          });
        }
      }
    } else if (current.parents) {
      for (const parentOid of current.parents) {
        await enqueue(parentOid);
      }
    }
  }

  return selected;
}

export async function getGitLog(
  tree: GitTreeReader,
  rootCid: CID,
  options?: { depth?: number; ref?: string },
): Promise<CommitInfo[]> {
  const depth = options?.depth ?? 20;
  const gitDirResult = await tree.resolvePath(rootCid, '.git');
  if (!gitDirResult || gitDirResult.type !== LinkType.Dir) {
    return [];
  }

  try {
    const headSha = options?.ref
      ? await resolveRevisionToCommit(tree, rootCid, options.ref)
      : await readGitHead(tree, rootCid);
    if (!headSha) return [];

    if (depth > 1) {
      const graph = await loadCommitGraph(tree, gitDirResult.cid);
      if (graph) {
        const selectedOids = await selectLogOidsFromGraph(
          tree,
          gitDirResult.cid,
          graph,
          headSha,
          depth,
        );
        if (selectedOids && selectedOids.length > 0) {
          const parsedBatch = await Promise.all(
            selectedOids.map(async sha => {
              const parsed = await getParsedCommitFromSha(tree, gitDirResult.cid, sha);
              return parsed ? { sha, parsed } : null;
            }),
          );
          const commits: CommitInfo[] = [];
          for (const item of parsedBatch) {
            if (!item) continue;
            commits.push({
              oid: item.sha,
              message: item.parsed.message,
              author: item.parsed.author,
              email: item.parsed.email,
              timestamp: item.parsed.timestamp,
              parent: item.parsed.parents,
            });
          }
          commits.sort((a, b) => b.timestamp - a.timestamp);
          return commits;
        }
      }
    }

    const commits: CommitInfo[] = [];
    const visited = new Set<string>();
    const queue = [headSha];
    const batchSize = 16;

    while (queue.length > 0 && commits.length < depth) {
      const batch: string[] = [];
      while (batch.length < batchSize && queue.length > 0 && commits.length + batch.length < depth) {
        const sha = queue.shift()!;
        if (!visited.has(sha)) {
          visited.add(sha);
          batch.push(sha);
        }
      }

      if (batch.length === 0) break;

      const parsedBatch = await Promise.all(
        batch.map(async sha => {
          const parsed = await getParsedCommitFromSha(tree, gitDirResult.cid, sha);
          return parsed ? { sha, parsed } : null;
        }),
      );

      for (const item of parsedBatch) {
        if (!item) continue;
        commits.push({
          oid: item.sha,
          message: item.parsed.message,
          author: item.parsed.author,
          email: item.parsed.email,
          timestamp: item.parsed.timestamp,
          parent: item.parsed.parents,
        });

        for (const parent of item.parsed.parents) {
          if (!visited.has(parent)) {
            queue.push(parent);
          }
        }
      }
    }

    commits.sort((a, b) => b.timestamp - a.timestamp);
    return commits;
  } catch {
    return [];
  }
}

export async function getGitCommitCount(
  tree: GitTreeReader,
  rootCid: CID,
  options?: { maxCount?: number; signal?: AbortSignal },
): Promise<number> {
  const maxCount = options?.maxCount ?? 10000;
  const gitDirResult = await tree.resolvePath(rootCid, '.git');
  if (!gitDirResult || gitDirResult.type !== LinkType.Dir) {
    return 0;
  }

  try {
    const [headSha, graph] = await Promise.all([
      readGitHead(tree, rootCid),
      loadCommitGraph(tree, gitDirResult.cid),
    ]);
    if (!headSha) return 0;

    const visitedExternal = new Set<string>();
    const visitedGraph = graph ? new Uint8Array(graph.totalCommits) : null;
    let graphCount = 0;
    const externalQueue: string[] = [];
    const graphQueue: number[] = [];

    const headIdx = graph ? graph.findIndex(headSha) : -1;
    if (headIdx >= 0 && visitedGraph) {
      visitedGraph[headIdx] = 1;
      graphCount = 1;
      graphQueue.push(headIdx);
    } else {
      externalQueue.push(headSha);
    }

    const totalVisited = () => visitedExternal.size + graphCount;
    const BATCH_SIZE = 50;
    let lastYield = Date.now();

    while ((externalQueue.length > 0 || graphQueue.length > 0) && totalVisited() < maxCount) {
      if (options?.signal?.aborted) return 0;

      if (graph && visitedGraph && graphQueue.length > 0) {
        let steps = 0;
        while (graphQueue.length > 0 && totalVisited() < maxCount) {
          const idx = graphQueue.pop()!;
          for (const parentIdx of graph.getParents(idx)) {
            if (!visitedGraph[parentIdx]) {
              visitedGraph[parentIdx] = 1;
              graphCount += 1;
              if (totalVisited() >= maxCount) break;
              graphQueue.push(parentIdx);
            }
          }
          if ((++steps & 0xfff) === 0 && Date.now() - lastYield >= 12) {
            await new Promise(resolve => setTimeout(resolve, 0));
            lastYield = Date.now();
            if (options?.signal?.aborted) return 0;
          }
        }
        continue;
      }

      if (Date.now() - lastYield >= 12) {
        await new Promise(resolve => setTimeout(resolve, 0));
        lastYield = Date.now();
        if (options?.signal?.aborted) return 0;
      }
      const remainingBudget = Math.max(0, maxCount - totalVisited());
      const batch = externalQueue.splice(0, Math.min(BATCH_SIZE, remainingBudget));
      const newShas: string[] = [];
      for (const sha of batch) {
        if (!visitedExternal.has(sha)) {
          visitedExternal.add(sha);
          newShas.push(sha);
        }
      }

      if (newShas.length === 0) continue;

      const results = await Promise.all(
        newShas.map(async sha => {
          const commit = await getParsedCommitFromSha(tree, gitDirResult.cid, sha);
          if (!commit) throw new Error(`Commit ${sha} could not be loaded`);
          return commit.parents;
        }),
      );

      for (const parents of results) {
        for (const parent of parents) {
          if (graph && visitedGraph) {
            const parentIdx = graph.findIndex(parent);
            if (parentIdx >= 0) {
              if (!visitedGraph[parentIdx]) {
                visitedGraph[parentIdx] = 1;
                graphCount += 1;
                graphQueue.push(parentIdx);
              }
              continue;
            }
          }
          if (!visitedExternal.has(parent)) {
            externalQueue.push(parent);
          }
        }
      }
    }

    return Math.min(totalVisited(), maxCount);
  } catch {
    return 0;
  }
}

const commitCountCache = new Map<string, number>();

export async function getGitCommitCountFast(
  tree: GitTreeReader,
  rootCid: CID,
  signal?: AbortSignal,
): Promise<number> {
  const gitDirResult = await tree.resolvePath(rootCid, '.git');
  if (!gitDirResult || gitDirResult.type !== LinkType.Dir) return 0;

  const cacheKey = gitDirCacheKey(gitDirResult.cid);
  const cached = commitCountCache.get(cacheKey);
  if (cached !== undefined) return cached;

  const count = await getGitCommitCount(tree, rootCid, { maxCount: Infinity, signal });
  if (count > 0) commitCountCache.set(cacheKey, count);
  return count;
}
