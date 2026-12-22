import { describe, expect, it } from 'vitest';
import {
  cidIdentityMatches,
  mergeCausalSnapshots,
  originalPathFromTombstone,
  tombstonePath,
  type CausalRootRef,
  type CausalSnapshot,
} from '../src/index.js';

function causalRoot(
  rootCid: string,
  publishedAt: number,
  seq: number,
  observed: Array<[string, number, string]> = [],
): CausalRootRef {
  return {
    rootCid,
    publishedAt,
    seq,
    observed: Object.fromEntries(observed.map(([w, s, cid]) => [w, { seq: s, rootCid: cid }])),
  };
}

describe('mergeCausalSnapshots', () => {
  it('matches encrypted CID against hash-only reference', () => {
    const hash = '31'.repeat(32);
    const key = '77'.repeat(32);
    expect(cidIdentityMatches(`${hash}:${key}`, hash)).toBe(true);
    expect(cidIdentityMatches(`${hash}:${key}`, hash.toUpperCase())).toBe(true);
    expect(cidIdentityMatches(`${hash}:${key}`, '32'.repeat(32))).toBe(false);
  });

  it('prefers causal descendant over newer wall-clock ancestor', () => {
    const ra = causalRoot('cid-a', 300, 1);
    const rb = causalRoot('cid-b', 100, 1, [['dev-a', 1, 'cid-a']]);
    const res = mergeCausalSnapshots(
      ['dev-a', 'dev-b'],
      [
        { writerId: 'dev-a', root: ra, entries: [{ path: 'x', hash: '01'.repeat(32), size: 1 }] },
        { writerId: 'dev-b', root: rb, entries: [{ path: 'x', hash: '02'.repeat(32), size: 1 }] },
      ],
    );
    expect(res.entries).toHaveLength(1);
    expect(res.entries[0]?.sourceWriterId).toBe('dev-b');
    expect(res.conflicts).toEqual([]);
  });

  it('resolves three-way conflict deterministically in any arrival order', () => {
    const s1: CausalSnapshot = {
      writerId: 'w1',
      root: causalRoot('cid-1', 100, 1),
      entries: [{ path: 'plans/1', hash: '01'.repeat(32), size: 10 }],
    };
    const s2: CausalSnapshot = {
      writerId: 'w2',
      root: causalRoot('cid-2', 200, 1),
      entries: [{ path: 'plans/1', hash: '02'.repeat(32), size: 12 }],
    };
    const s3: CausalSnapshot = {
      writerId: 'w3',
      root: causalRoot('cid-3', 300, 1, [
        ['w1', 1, 'cid-1'],
        ['w2', 1, 'cid-2'],
      ]),
      entries: [{ path: 'plans/1', hash: '03'.repeat(32), size: 14 }],
    };

    const a = mergeCausalSnapshots(['w1', 'w2', 'w3'], [s1, s2, s3]);
    const b = mergeCausalSnapshots(['w1', 'w2', 'w3'], [s3, s2, s1]);
    expect(a).toEqual(b);
    expect(a.entries[0]?.sourceWriterId).toBe('w3');
    expect(a.conflicts).toEqual([]);
  });

  it('converges identical contentHash across different CIDs without conflict', () => {
    const res = mergeCausalSnapshots(
      ['dev-a', 'dev-b'],
      [
        {
          writerId: 'dev-a',
          root: causalRoot('cid-a', 100, 1),
          entries: [{ path: 'x', hash: '01'.repeat(32), contentHash: '09'.repeat(32), size: 1024 }],
        },
        {
          writerId: 'dev-b',
          root: causalRoot('cid-b', 200, 1),
          entries: [{ path: 'x', hash: '02'.repeat(32), contentHash: '09'.repeat(32), size: 1024 }],
        },
      ],
    );
    expect(res.entries).toHaveLength(1);
    expect(res.conflicts).toEqual([]);
  });

  it('records write_write conflict identically regardless of arrival order', () => {
    const sa: CausalSnapshot = {
      writerId: 'dev-a',
      root: causalRoot('cid-a', 100, 1),
      entries: [{ path: 'x', hash: '01'.repeat(32), size: 1 }],
    };
    const sb: CausalSnapshot = {
      writerId: 'dev-b',
      root: causalRoot('cid-b', 200, 1),
      entries: [{ path: 'x', hash: '02'.repeat(32), size: 1 }],
    };
    const forward = mergeCausalSnapshots(['dev-a', 'dev-b'], [sa, sb]);
    const reverse = mergeCausalSnapshots(['dev-a', 'dev-b'], [sb, sa]);
    expect(forward).toEqual(reverse);
    expect(forward.conflicts).toEqual(['x']);
    expect(forward.conflictDetails[0]?.kind).toBe('write_write');
    expect(forward.conflictDetails[0]?.entries.map((e) => e.writerId)).toEqual(['dev-a', 'dev-b']);
  });

  it('records write_delete conflict and preserves suppressed write', () => {
    const res = mergeCausalSnapshots(
      ['dev-a', 'dev-b'],
      [
        {
          writerId: 'dev-a',
          root: causalRoot('cid-a', 100, 1),
          entries: [{ path: 'x', hash: '01'.repeat(32), size: 1 }],
        },
        {
          writerId: 'dev-b',
          root: causalRoot('cid-b', 200, 1),
          entries: [],
          tombstones: [{ path: 'x', tombstonedAt: 200 }],
        },
      ],
    );
    expect(res.entries).toEqual([]);
    expect(res.suppressedEntries).toHaveLength(1);
    expect(res.suppressedEntries[0]?.entry.sourceWriterId).toBe('dev-a');
    expect(res.conflicts).toEqual(['x']);
    expect(res.conflictDetails[0]?.kind).toBe('write_delete');
    expect(res.conflictDetails[0]?.tombstone?.writerId).toBe('dev-b');
  });

  it('ignores unauthorized writers and applies localOnly fallback', () => {
    const res = mergeCausalSnapshots(
      ['dev-a', 'dev-local'],
      [
        {
          writerId: 'dev-a',
          root: causalRoot('cid-a', 100, 1),
          entries: [{ path: 'shared', hash: '01'.repeat(32), size: 1 }],
        },
        {
          writerId: 'dev-evil',
          root: causalRoot('cid-evil', 999, 9),
          entries: [{ path: 'shared', hash: '09'.repeat(32), size: 1 }],
        },
        {
          writerId: 'dev-local',
          root: { ...causalRoot('cid-local', 500, 1), localOnly: true },
          entries: [
            { path: 'shared', hash: '05'.repeat(32), size: 1 },
            { path: 'only-local', hash: '06'.repeat(32), size: 2 },
          ],
        },
      ],
    );
    expect(res.entries.map((e) => [e.path, e.sourceWriterId])).toEqual([
      ['only-local', 'dev-local'],
      ['shared', 'dev-a'],
    ]);
    expect(res.conflicts).toEqual([]);
  });

  it('round-trips tombstone paths', () => {
    expect(tombstonePath('a/b.txt')).toBe('.hashtree/tombstones/a/b.txt');
    expect(originalPathFromTombstone('.hashtree/tombstones/a/b.txt')).toBe('a/b.txt');
    expect(originalPathFromTombstone('a/b.txt')).toBeUndefined();
  });
});
