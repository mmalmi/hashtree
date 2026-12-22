export const META_DIR = '.hashtree';
export const ROOT_META_PATH = '.hashtree/root.json';
export const TOMBSTONE_PREFIX = '.hashtree/tombstones';
export const CONFLICTS_PREFIX = '.hashtree/conflicts';

export interface CausalParent {
  writerId: string;
  seq: number;
  rootCid: string;
}

export interface CausalObservation {
  seq: number;
  rootCid: string;
}

export interface CausalRootRef {
  rootCid: string;
  /** Unix-seconds publication time; used for display and fallback ordering. */
  publishedAt: number;
  /** Monotonic per-writer sequence number (0 = legacy / non-causal). */
  seq: number;
  parents?: readonly CausalParent[];
  observed?: Readonly<Record<string, CausalObservation>>;
  localOnly?: boolean;
}

export interface CausalEntry {
  path: string;
  /** Content-addressed blob or chunk-tree hash (hex). */
  hash: string;
  size: number;
  /** Optional plaintext/canonical whole-content SHA-256 hash (hex). */
  contentHash?: string;
  modifiedAt?: number;
}

export interface CausalTombstone {
  path: string;
  tombstonedAt: number;
}

export interface CausalSnapshot {
  writerId: string;
  root: CausalRootRef;
  entries: readonly CausalEntry[];
  tombstones?: readonly CausalTombstone[];
}

export type RootRelation = 'same' | 'left_descends' | 'right_descends' | 'concurrent';

export interface MergedCausalEntry {
  path: string;
  hash: string;
  size: number;
  contentHash?: string;
  modifiedAt?: number;
  sourceWriterId: string;
  publishedAt: number;
}

export interface SuppressedCausalEntry {
  entry: MergedCausalEntry;
  tombstoneWriterId: string;
  tombstoneRoot: CausalRootRef;
  tombstonedAt: number;
}

export interface MergedCausalTombstone {
  path: string;
  tombstonedAt: number;
  sourceWriterId: string;
  sourceRoot: CausalRootRef;
}

export type CausalConflictKind = 'write_write' | 'write_delete';

export interface CausalConflictEntry {
  writerId: string;
  seq: number;
  rootCid: string;
  publishedAt: number;
  contentHash: string;
  contentCidHash: string;
  size: number;
  modifiedAt?: number;
}

export interface CausalConflictTombstone {
  writerId: string;
  seq: number;
  rootCid: string;
  tombstonedAt: number;
}

export interface CausalConflict {
  path: string;
  kind: CausalConflictKind;
  entries: CausalConflictEntry[];
  tombstone?: CausalConflictTombstone;
}

export interface CausalMergeResult {
  entries: MergedCausalEntry[];
  suppressedEntries: SuppressedCausalEntry[];
  tombstones: MergedCausalTombstone[];
  suppressedPaths: string[];
  conflicts: string[];
  conflictDetails: CausalConflict[];
}

const HEX_64 = /^[0-9a-fA-F]{64}$/;

function parseCidHashHex(cid: string): string | undefined {
  const colon = cid.indexOf(':');
  if (colon === -1) {
    return HEX_64.test(cid) ? cid.toLowerCase() : undefined;
  }
  const hash = cid.slice(0, colon);
  const key = cid.slice(colon + 1);
  return HEX_64.test(hash) && HEX_64.test(key) ? hash.toLowerCase() : undefined;
}

export function tombstonePath(path: string): string {
  const trimmed = path.replace(/^\/+|\/+$/g, '');
  return `${TOMBSTONE_PREFIX}/${trimmed}`;
}

export function originalPathFromTombstone(path: string): string | undefined {
  const prefix = `${TOMBSTONE_PREFIX}/`;
  return path.startsWith(prefix) ? path.slice(prefix.length) : undefined;
}

export function cidIdentityMatches(left: string, right: string): boolean {
  if (left === right) return true;
  const lh = parseCidHashHex(left);
  const rh = parseCidHashHex(right);
  return lh !== undefined && lh === rh;
}

export function rootReferenceCovers(
  seq: number,
  cid: string,
  candidateSeq: number,
  candidateCid: string,
): boolean {
  if (seq === 0 || candidateSeq === 0 || seq === candidateSeq) {
    return cidIdentityMatches(cid, candidateCid);
  }
  return seq > candidateSeq;
}

export function isCausalRoot(root: CausalRootRef): boolean {
  if (root.seq > 0) return true;
  if (root.parents && root.parents.length > 0) return true;
  if (root.observed && Object.keys(root.observed).length > 0) return true;
  return false;
}

function rootObserves(
  newerWriter: string,
  newerRoot: CausalRootRef,
  candidateWriter: string,
  candidateRoot: CausalRootRef,
): boolean {
  if (cidIdentityMatches(newerRoot.rootCid, candidateRoot.rootCid)) return true;
  if (
    newerWriter === candidateWriter &&
    newerRoot.seq > 0 &&
    candidateRoot.seq > 0 &&
    newerRoot.seq > candidateRoot.seq
  ) {
    return true;
  }
  if (
    newerRoot.parents?.some(
      (parent) =>
        parent.writerId === candidateWriter &&
        rootReferenceCovers(parent.seq, parent.rootCid, candidateRoot.seq, candidateRoot.rootCid),
    )
  ) {
    return true;
  }
  const obs = newerRoot.observed?.[candidateWriter];
  if (obs) {
    return rootReferenceCovers(obs.seq, obs.rootCid, candidateRoot.seq, candidateRoot.rootCid);
  }
  return false;
}

export function causalRelation(
  leftWriter: string,
  left: CausalRootRef,
  rightWriter: string,
  right: CausalRootRef,
): RootRelation {
  if (leftWriter === rightWriter && left.seq > 0 && right.seq > 0 && left.seq !== right.seq) {
    return left.seq > right.seq ? 'left_descends' : 'right_descends';
  }
  if (cidIdentityMatches(left.rootCid, right.rootCid)) return 'same';
  const leftDescends = rootObserves(leftWriter, left, rightWriter, right);
  const rightDescends = rootObserves(rightWriter, right, leftWriter, left);
  if (leftDescends && !rightDescends) return 'left_descends';
  if (!leftDescends && rightDescends) return 'right_descends';
  return 'concurrent';
}

function cmpStr(a: string, b: string): number {
  return a < b ? -1 : a > b ? 1 : 0;
}

function identityHash(entry: CausalEntry): string {
  return (entry.contentHash ?? entry.hash).toLowerCase();
}

function entryIdentityMatches(left: CausalEntry, right: CausalEntry): boolean {
  return left.size === right.size && identityHash(left) === identityHash(right);
}

interface WriteCandidate {
  entry: CausalEntry;
  writerId: string;
  root: CausalRootRef;
}

interface TombstoneCandidate {
  tombstonedAt: number;
  writerId: string;
  root: CausalRootRef;
}

function cmpWriteFallback(left: WriteCandidate, right: WriteCandidate): number {
  return (
    left.root.publishedAt - right.root.publishedAt ||
    cmpStr(left.writerId, right.writerId) ||
    left.root.seq - right.root.seq ||
    cmpStr(left.root.rootCid, right.root.rootCid) ||
    cmpStr(identityHash(left.entry), identityHash(right.entry))
  );
}

function cmpTombstoneFallback(left: TombstoneCandidate, right: TombstoneCandidate): number {
  return (
    left.tombstonedAt - right.tombstonedAt ||
    cmpStr(left.writerId, right.writerId) ||
    left.root.seq - right.root.seq ||
    cmpStr(left.root.rootCid, right.root.rootCid)
  );
}

function writeMaximalFrontier(candidates: WriteCandidate[]): WriteCandidate[] {
  const frontier: WriteCandidate[] = [];
  for (let i = 0; i < candidates.length; i++) {
    const cand = candidates[i]!;
    let dominated = false;
    for (let j = 0; j < candidates.length; j++) {
      if (i === j) continue;
      const other = candidates[j]!;
      if (causalRelation(other.writerId, other.root, cand.writerId, cand.root) === 'left_descends') {
        dominated = true;
        break;
      }
    }
    if (!dominated) frontier.push(cand);
  }
  return frontier;
}

function tombstoneMaximalFrontier(candidates: TombstoneCandidate[]): TombstoneCandidate[] {
  const frontier: TombstoneCandidate[] = [];
  for (let i = 0; i < candidates.length; i++) {
    const cand = candidates[i]!;
    let dominated = false;
    for (let j = 0; j < candidates.length; j++) {
      if (i === j) continue;
      const other = candidates[j]!;
      if (causalRelation(other.writerId, other.root, cand.writerId, cand.root) === 'left_descends') {
        dominated = true;
        break;
      }
    }
    if (!dominated) frontier.push(cand);
  }
  return frontier;
}

function tombstoneSuppressesWrite(tomb: TombstoneCandidate, write: WriteCandidate): boolean {
  if (
    tomb.writerId === write.writerId &&
    cidIdentityMatches(tomb.root.rootCid, write.root.rootCid)
  ) {
    return false;
  }
  const rel = causalRelation(tomb.writerId, tomb.root, write.writerId, write.root);
  if (rel === 'same' || rel === 'left_descends') return true;
  if (rel === 'right_descends') return false;
  return tomb.tombstonedAt >= write.root.publishedAt;
}

function toMergedEntry(c: WriteCandidate): MergedCausalEntry {
  return {
    path: c.entry.path,
    hash: c.entry.hash,
    size: c.entry.size,
    ...(c.entry.contentHash !== undefined ? { contentHash: c.entry.contentHash } : {}),
    ...(c.entry.modifiedAt !== undefined ? { modifiedAt: c.entry.modifiedAt } : {}),
    sourceWriterId: c.writerId,
    publishedAt: c.root.publishedAt,
  };
}

function toConflictEntry(c: WriteCandidate): CausalConflictEntry {
  return {
    writerId: c.writerId,
    seq: c.root.seq,
    rootCid: c.root.rootCid,
    publishedAt: c.root.publishedAt,
    contentHash: identityHash(c.entry),
    contentCidHash: c.entry.hash.toLowerCase(),
    size: c.entry.size,
    ...(c.entry.modifiedAt !== undefined ? { modifiedAt: c.entry.modifiedAt } : {}),
  };
}

function insertConflictEntry(entries: CausalConflictEntry[], entry: CausalConflictEntry): void {
  const exists = entries.some(
    (e) =>
      e.writerId === entry.writerId &&
      e.seq === entry.seq &&
      e.rootCid === entry.rootCid &&
      e.contentHash === entry.contentHash,
  );
  if (!exists) {
    entries.push(entry);
    entries.sort(
      (a, b) =>
        cmpStr(a.writerId, b.writerId) ||
        a.seq - b.seq ||
        cmpStr(a.rootCid, b.rootCid) ||
        cmpStr(a.contentHash, b.contentHash),
    );
  }
}

export function mergeCausalSnapshots(
  authorizedWriters: Iterable<string>,
  snapshots: Iterable<CausalSnapshot>,
): CausalMergeResult {
  const allow = new Set(authorizedWriters);
  const normalWrites = new Map<string, WriteCandidate[]>();
  const normalTombstones = new Map<string, TombstoneCandidate[]>();
  const localWrites = new Map<string, WriteCandidate[]>();
  const localTombstones = new Map<string, TombstoneCandidate[]>();

  for (const snap of snapshots) {
    if (!allow.has(snap.writerId)) continue;
    const wTarget = snap.root.localOnly ? localWrites : normalWrites;
    for (const entry of snap.entries) {
      let list = wTarget.get(entry.path);
      if (!list) {
        list = [];
        wTarget.set(entry.path, list);
      }
      list.push({ entry, writerId: snap.writerId, root: snap.root });
    }
    const tTarget = snap.root.localOnly ? localTombstones : normalTombstones;
    for (const tomb of snap.tombstones ?? []) {
      let list = tTarget.get(tomb.path);
      if (!list) {
        list = [];
        tTarget.set(tomb.path, list);
      }
      list.push({ tombstonedAt: tomb.tombstonedAt, writerId: snap.writerId, root: snap.root });
    }
  }

  const winningWrites = new Map<string, WriteCandidate>();
  const conflicts = new Set<string>();
  const conflictDetails = new Map<string, CausalConflict>();

  for (const [path, candidates] of normalWrites) {
    const frontier = writeMaximalFrontier(candidates);
    if (frontier.length === 0) continue;
    let winner = frontier[0]!;
    for (let i = 1; i < frontier.length; i++) {
      if (cmpWriteFallback(frontier[i]!, winner) > 0) winner = frontier[i]!;
    }
    winningWrites.set(path, winner);

    const causalFrontier = frontier.filter((c) => isCausalRoot(c.root));
    const hasDivergent =
      causalFrontier.length >= 2 &&
      causalFrontier.slice(1).some((c) => !entryIdentityMatches(c.entry, causalFrontier[0]!.entry));
    if (hasDivergent) {
      const entries: CausalConflictEntry[] = [];
      for (const c of causalFrontier) insertConflictEntry(entries, toConflictEntry(c));
      conflicts.add(path);
      conflictDetails.set(path, { path, kind: 'write_write', entries });
    }
  }

  const winningTombstones = new Map<string, TombstoneCandidate>();
  for (const [path, candidates] of normalTombstones) {
    const frontier = tombstoneMaximalFrontier(candidates);
    if (frontier.length === 0) continue;
    let winner = frontier[0]!;
    for (let i = 1; i < frontier.length; i++) {
      if (cmpTombstoneFallback(frontier[i]!, winner) > 0) winner = frontier[i]!;
    }
    winningTombstones.set(path, winner);
  }

  for (const [path, candidates] of localWrites) {
    if (winningWrites.has(path) || winningTombstones.has(path)) continue;
    const frontier = writeMaximalFrontier(candidates);
    if (frontier.length === 0) continue;
    let winner = frontier[0]!;
    for (let i = 1; i < frontier.length; i++) {
      if (cmpWriteFallback(frontier[i]!, winner) > 0) winner = frontier[i]!;
    }
    winningWrites.set(path, winner);
  }

  for (const [path, candidates] of localTombstones) {
    if (winningWrites.has(path) || winningTombstones.has(path)) continue;
    const frontier = tombstoneMaximalFrontier(candidates);
    if (frontier.length === 0) continue;
    let winner = frontier[0]!;
    for (let i = 1; i < frontier.length; i++) {
      if (cmpTombstoneFallback(frontier[i]!, winner) > 0) winner = frontier[i]!;
    }
    winningTombstones.set(path, winner);
  }

  const entries: MergedCausalEntry[] = [];
  const suppressedEntries: SuppressedCausalEntry[] = [];
  const tombstones: MergedCausalTombstone[] = [];
  const suppressedPathSet = new Set<string>();

  const sortedWritePaths = Array.from(winningWrites.keys()).sort(cmpStr);
  for (const path of sortedWritePaths) {
    const write = winningWrites.get(path)!;
    const tomb = winningTombstones.get(path);
    if (tomb) {
      const isWriteDeleteConflict =
        isCausalRoot(write.root) &&
        isCausalRoot(tomb.root) &&
        !write.root.localOnly &&
        !tomb.root.localOnly &&
        causalRelation(write.writerId, write.root, tomb.writerId, tomb.root) === 'concurrent';
      if (isWriteDeleteConflict) {
        const existing = conflictDetails.get(path);
        const belongsToConflictingWrite =
          existing?.entries.some(
            (e) =>
              e.writerId === tomb.writerId && cidIdentityMatches(e.rootCid, tomb.root.rootCid),
          ) ?? false;
        if (!belongsToConflictingWrite) {
          conflicts.add(path);
          const detail: CausalConflict = existing ?? {
            path,
            kind: 'write_delete',
            entries: [],
          };
          detail.kind = 'write_delete';
          insertConflictEntry(detail.entries, toConflictEntry(write));
          detail.tombstone = {
            writerId: tomb.writerId,
            seq: tomb.root.seq,
            rootCid: tomb.root.rootCid,
            tombstonedAt: tomb.tombstonedAt,
          };
          conflictDetails.set(path, detail);
        }
      }
    }

    if (tomb && tombstoneSuppressesWrite(tomb, write)) {
      suppressedEntries.push({
        entry: toMergedEntry(write),
        tombstoneWriterId: tomb.writerId,
        tombstoneRoot: tomb.root,
        tombstonedAt: tomb.tombstonedAt,
      });
      suppressedPathSet.add(path);
    } else {
      entries.push(toMergedEntry(write));
    }
  }

  const sortedTombPaths = Array.from(winningTombstones.keys()).sort(cmpStr);
  for (const path of sortedTombPaths) {
    const tomb = winningTombstones.get(path)!;
    tombstones.push({
      path,
      tombstonedAt: tomb.tombstonedAt,
      sourceWriterId: tomb.writerId,
      sourceRoot: tomb.root,
    });
    if (!winningWrites.has(path)) {
      suppressedPathSet.add(path);
    }
  }

  const sortedConflicts = Array.from(conflicts).sort(cmpStr);
  const sortedDetails = sortedConflicts
    .map((p) => conflictDetails.get(p))
    .filter((d): d is CausalConflict => d !== undefined);

  return {
    entries,
    suppressedEntries,
    tombstones,
    suppressedPaths: Array.from(suppressedPathSet).sort(cmpStr),
    conflicts: sortedConflicts,
    conflictDetails: sortedDetails,
  };
}
