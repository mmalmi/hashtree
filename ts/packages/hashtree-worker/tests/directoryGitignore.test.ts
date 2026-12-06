import { describe, expect, it } from 'vitest';
import {
  DEFAULT_IGNORE_PATTERNS,
  filterByGitignore,
  isIgnored,
  parseGitignore,
} from '../src/gitignore.js';
import {
  applyDefaultIgnoreFilter,
  applyGitignoreFilter,
  findGitignoreFile,
} from '../src/directory.js';

describe('gitignore and directory upload helpers', () => {
  it('filters files respecting parent directories, negations, and globstars', () => {
    const patterns = parseGitignore('node_modules/\n!important.txt\n*.log\n**/*.map\nsrc/**/*.test.ts\ntmp/**\n.env*');
    const result = filterByGitignore([
      { relativePath: 'src/index.ts' },
      { relativePath: 'src/pkg/foo.test.ts' },
      { relativePath: 'node_modules/pkg/index.js' },
      { relativePath: 'debug.log' },
      { relativePath: 'dist/bundle.js.map' },
      { relativePath: 'tmp/cache/a.txt' },
      { relativePath: 'apps/.env.local' },
      { relativePath: 'apps/my.env' },
    ], patterns);

    expect(result.included.map((f) => f.relativePath)).toEqual(['src/index.ts', 'apps/my.env']);
    expect(result.excluded.map((f) => f.relativePath)).toEqual([
      'src/pkg/foo.test.ts',
      'node_modules/pkg/index.js',
      'debug.log',
      'dist/bundle.js.map',
      'tmp/cache/a.txt',
      'apps/.env.local',
    ]);
    expect(isIgnored('.DS_Store', false, DEFAULT_IGNORE_PATTERNS)).toBe(true);
  });

  it('handles pathological wildcards and invalid character classes in bounded time', () => {
    const patterns = parseGitignore('!\n/\n[z-a]\n[\\]\n' + 'a*'.repeat(20) + 'b');
    const start = performance.now();
    const result = filterByGitignore([
      { relativePath: 'a'.repeat(40) + 'c' },
      { relativePath: 'normal.txt' },
    ], patterns);
    expect(performance.now() - start).toBeLessThan(250);
    expect(result.included.map((f) => f.relativePath)).toEqual(['a'.repeat(40) + 'c', 'normal.txt']);
  });

  it('finds root .gitignore and applies default + custom filters', () => {
    const fakeFile = {} as File;
    const files = [
      { file: fakeFile, relativePath: 'proj/.gitignore' },
      { file: fakeFile, relativePath: 'proj/.DS_Store' },
      { file: fakeFile, relativePath: 'proj/app.ts' },
      { file: fakeFile, relativePath: 'proj/build.log' },
    ];
    expect(findGitignoreFile(files, 'proj')?.relativePath).toBe('proj/.gitignore');
    const filtered = applyGitignoreFilter(files, parseGitignore('*.log'));
    expect(filtered.included.map((f) => f.relativePath)).toEqual(['proj/.gitignore', 'proj/app.ts']);
    const defaultsOnly = applyDefaultIgnoreFilter(files);
    expect(defaultsOnly.excluded.map((f) => f.relativePath)).toEqual(['proj/.DS_Store']);
  });
});
