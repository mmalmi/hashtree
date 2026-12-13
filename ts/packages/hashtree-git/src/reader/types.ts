import type { CID, LinkType, TreeEntry, TreeNode } from '@hashtree/core';

export type GitObjectFormat = 'sha1' | 'sha256';

export interface GitTreeReader {
  resolvePath(rootCid: CID, path: string): Promise<{ cid: CID; type: LinkType } | null>;
  readFile(cid: CID): Promise<Uint8Array | null>;
  readFileRange?(cid: CID, start: number, end: number): Promise<Uint8Array | null>;
  getTreeNode?(cid: CID): Promise<TreeNode | null>;
  listDirectory(cid: CID): Promise<TreeEntry[]>;
}

export interface PackedRefEntry {
  sha: string;
  peeled?: string;
}

export interface CommitInfo {
  oid: string;
  message: string;
  author: string;
  email: string;
  timestamp: number;
  parent: string[];
}

export interface GitObject {
  type: string;
  content: Uint8Array;
}

export interface ParsedCommit {
  tree: string;
  parents: string[];
  author: string;
  email: string;
  timestamp: number;
  message: string;
}

export interface ParsedTag {
  object: string;
  type: string;
}

export interface CommitDetails extends CommitInfo {
  tree: string;
}

export interface CommitTreeEntry {
  name: string;
  data: Uint8Array;
  isDir: boolean;
}

export interface DiffEntry {
  path: string;
  status: 'added' | 'deleted' | 'modified';
  oldHash?: string;
  newHash?: string;
  oldMode?: string;
  newMode?: string;
}

export interface GitRefsResult {
  branches: string[];
  currentBranch: string | null;
  tags: string[];
  tagsByCommit: Record<string, string[]>;
}

export type GitRefNamesResult = Omit<GitRefsResult, 'tagsByCommit'>;
export type GitBranchNamesResult = Pick<GitRefsResult, 'branches' | 'currentBranch'>;

export type MissingGitObjectSource = (gitDirCid: CID, sha: string) => Promise<GitObject | null>;

export function isIncompleteLog(commits: CommitInfo[], depth: number): boolean {
  if (!commits.length || commits.length >= depth) return false;
  const found = new Set(commits.map(commit => commit.oid));
  return commits.some(commit => commit.parent.some(parent => !found.has(parent)));
}
