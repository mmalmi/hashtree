import { execFileSync } from 'node:child_process';
import { mkdtempSync, mkdirSync, readdirSync, readFileSync, rmSync, statSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { describe, expect, it } from 'vitest';
import { HashTree, LinkType, MemoryStore, type CID, type DirEntry } from '@hashtree/core';
import {
  detectGitObjectFormat,
  getCommitDiffEntries,
  getCommitInfo,
  getCommitTreeEntries,
  getFileAtCommit,
  getGitCommitCount,
  getGitLog,
  getRootCommit,
  hasCommitGraph,
  isAncestorCommit,
  isFullSha,
  loadCommitGraph,
  prepareBloomPathQuery,
  readGitHead,
  readGitRefs,
  resolveRevisionToCommit,
  type GitObjectFormat,
} from '../src/index.js';

function git(cwd: string, args: string[]): string {
  return execFileSync('git', args, {
    cwd,
    encoding: 'utf8',
    env: {
      ...process.env,
      GIT_AUTHOR_NAME: 'Test Author',
      GIT_AUTHOR_EMAIL: 'test@example.com',
      GIT_COMMITTER_NAME: 'Test Author',
      GIT_COMMITTER_EMAIL: 'test@example.com',
    },
  }).trim();
}

async function importDirToHashTree(tree: HashTree, dirPath: string): Promise<CID> {
  const names = readdirSync(dirPath).sort();
  const entries: DirEntry[] = [];
  for (const name of names) {
    const fullPath = join(dirPath, name);
    const st = statSync(fullPath);
    if (st.isDirectory()) {
      const subCid = await importDirToHashTree(tree, fullPath);
      entries.push({ name, cid: subCid, size: 0, type: LinkType.Dir });
    } else if (st.isFile()) {
      const data = new Uint8Array(readFileSync(fullPath));
      const { cid, size } = await tree.putFile(data);
      entries.push({ name, cid, size, type: LinkType.File });
    }
  }
  const { cid } = await tree.putDirectory(entries);
  return cid;
}

async function buildFixtureRepo(format: GitObjectFormat, packed: boolean): Promise<{
  tree: HashTree;
  rootCid: CID;
  commit1: string;
  commit2: string;
  commit3: string;
  cleanup: () => void;
}> {
  const dir = mkdtempSync(join(tmpdir(), `hashtree-git-${format}-`));
  try {
    git(dir, ['init', `--object-format=${format}`, '-b', 'main']);
    writeFileSync(join(dir, 'README.md'), `# ${format} repo\n`);
    mkdirSync(join(dir, 'src'), { recursive: true });
    writeFileSync(join(dir, 'src/hello.ts'), 'export const value = 1;\n');
    git(dir, ['add', '.']);
    git(dir, ['commit', '-m', 'Initial commit']);
    const commit1 = git(dir, ['rev-parse', 'HEAD']);

    git(dir, ['tag', '-a', 'v1.0', '-m', 'Release 1.0']);

    writeFileSync(join(dir, 'src/hello.ts'), 'export const value = 2;\n');
    writeFileSync(join(dir, 'notes.txt'), 'second commit\n');
    git(dir, ['add', '.']);
    git(dir, ['commit', '-m', 'Update hello and add notes']);
    const commit2 = git(dir, ['rev-parse', 'HEAD']);

    git(dir, ['checkout', '-b', 'feature']);
    writeFileSync(join(dir, 'feature.txt'), 'feature branch\n');
    git(dir, ['add', '.']);
    git(dir, ['commit', '-m', 'Feature work']);
    const commit3 = git(dir, ['rev-parse', 'HEAD']);

    git(dir, ['checkout', 'main']);

    if (packed) {
      git(dir, ['repack', '-a', '-d']);
      git(dir, ['pack-refs', '--all']);
      git(dir, ['commit-graph', 'write', '--reachable', '--split', '--changed-paths']);
    }

    const store = new MemoryStore();
    const tree = new HashTree({ store });
    const rootCid = await importDirToHashTree(tree, dir);
    return {
      tree,
      rootCid,
      commit1,
      commit2,
      commit3,
      cleanup: () => rmSync(dir, { recursive: true, force: true }),
    };
  } catch (err) {
    rmSync(dir, { recursive: true, force: true });
    throw err;
  }
}

describe('pure-TS Git-on-Hashtree reader (SHA-1 and SHA-256)', () => {
  it('validates both 40-hex SHA-1 and 64-hex SHA-256 OIDs', () => {
    expect(isFullSha('a'.repeat(40))).toBe(true);
    expect(isFullSha('b'.repeat(64))).toBe(true);
    expect(isFullSha('c'.repeat(41))).toBe(false);
    expect(isFullSha('g'.repeat(40))).toBe(false);
  });

  for (const format of ['sha1', 'sha256'] as const) {
    for (const packed of [false, true]) {
      it(`reads ${format} ${packed ? 'packed + commit-graph' : 'loose'} repo cleanly`, async () => {
        const fixture = await buildFixtureRepo(format, packed);
        try {
          const { tree, rootCid, commit1, commit2, commit3 } = fixture;
          const expectedLen = format === 'sha256' ? 64 : 40;
          expect(commit1.length).toBe(expectedLen);
          expect(commit2.length).toBe(expectedLen);
          expect(commit3.length).toBe(expectedLen);

          const gitDir = await tree.resolvePath(rootCid, '.git');
          expect(gitDir).not.toBeNull();
          expect(await detectGitObjectFormat(tree, gitDir!.cid)).toBe(format);

          expect(await readGitHead(tree, rootCid)).toBe(commit2);

          const refs = await readGitRefs(tree, rootCid);
          expect(refs.currentBranch).toBe('main');
          expect(refs.branches).toEqual(['feature', 'main']);
          expect(refs.tags).toEqual(['v1.0']);
          expect(refs.tagsByCommit[commit1]).toEqual(['v1.0']);

          expect(await resolveRevisionToCommit(tree, rootCid, 'v1.0')).toBe(commit1);
          expect(await resolveRevisionToCommit(tree, rootCid, 'feature')).toBe(commit3);
          expect(await resolveRevisionToCommit(tree, rootCid, commit2.slice(0, 8))).toBe(commit2);

          const log = await getGitLog(tree, rootCid, { depth: 10 });
          expect(log.map(c => c.oid)).toEqual([commit2, commit1]);
          expect(await getGitCommitCount(tree, rootCid)).toBe(2);
          expect(await getRootCommit(tree, rootCid)).toBe(commit1);
          expect(await isAncestorCommit(tree, rootCid, commit1, commit3)).toBe(true);
          expect(await isAncestorCommit(tree, rootCid, commit3, commit2)).toBe(false);

          const info = await getCommitInfo(tree, rootCid, commit2);
          expect(info?.message).toBe('Update hello and add notes');
          expect(info?.author).toBe('Test Author');

          const diffEntries = await getCommitDiffEntries(tree, rootCid, commit2);
          expect(diffEntries.map(e => `${e.status}:${e.path}`)).toEqual([
            'added:notes.txt',
            'modified:src/hello.ts',
          ]);

          const fileV1 = await getFileAtCommit(tree, rootCid, commit1, 'src/hello.ts');
          expect(new TextDecoder().decode(fileV1!)).toBe('export const value = 1;\n');
          const fileV2 = await getFileAtCommit(tree, rootCid, commit2, 'src/hello.ts');
          expect(new TextDecoder().decode(fileV2!)).toBe('export const value = 2;\n');

          const treeEntries = await getCommitTreeEntries(tree, rootCid, commit2);
          expect(treeEntries.filter(e => !e.isDir).map(e => e.name).sort()).toEqual([
            'README.md',
            'notes.txt',
            'src/hello.ts',
          ]);

          expect(await hasCommitGraph(tree, rootCid)).toBe(packed);
          if (packed) {
            const graph = await loadCommitGraph(tree, gitDir!.cid);
            expect(graph).not.toBeNull();
            expect(graph!.hashLen).toBe(format === 'sha256' ? 32 : 20);
            const idx2 = graph!.findIndex(commit2);
            expect(idx2).toBeGreaterThanOrEqual(0);
            expect(graph!.getOidHex(idx2)).toBe(commit2);
            expect(graph!.hasBloomFilters).toBe(true);
            expect(
              graph!.maybePathChangedFromFirstParent(idx2, prepareBloomPathQuery('notes.txt')),
            ).toBe(true);
          }
        } finally {
          fixture.cleanup();
        }
      });
    }
  }
});
