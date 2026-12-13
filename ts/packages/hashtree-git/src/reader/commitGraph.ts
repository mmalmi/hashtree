import { fromHex, LinkType, type CID, type TreeEntry } from '@hashtree/core';
import { LRUCache } from './lruCache.js';
import { gitDirCacheKey, readFileSpan } from './packs.js';
import type { GitTreeReader } from './types.js';

const CGPH_MAGIC = 0x43475048; // "CGPH"
const CHUNK_OIDF = 0x4f494446; // OID Fanout
const CHUNK_OIDL = 0x4f49444c; // OID Lookup
const CHUNK_CDAT = 0x43444154; // Commit Data
const CHUNK_EDGE = 0x45444745; // Extra Edge List
const CHUNK_BASE = 0x42415345; // Base Graphs List
const CHUNK_BIDX = 0x42494458; // Changed-path Bloom Filter Index
const CHUNK_BDAT = 0x42444154; // Changed-path Bloom Filter Data

const PARENT_NONE = 0x70000000;
const EXTRA_EDGE_BIT = 0x80000000;
const LAST_EDGE_BIT = 0x80000000;

const BLOOM_SEED_0 = 0x293ae76f;
const BLOOM_SEED_1 = 0x7e646e2c;

const HEX = Array.from({ length: 256 }, (_, byte) => byte.toString(16).padStart(2, '0'));
const textEncoder = new TextEncoder();
const textDecoder = new TextDecoder();

function bytesToHex(bytes: Uint8Array, start: number, length: number): string {
  let out = '';
  const end = start + length;
  for (let i = start; i < end; i++) out += HEX[bytes[i]];
  return out;
}

function rotl32(value: number, bits: number): number {
  return ((value << bits) | (value >>> (32 - bits))) >>> 0;
}

function murmur3SeededV2(seed: number, bytes: Uint8Array): number {
  const c1 = 0xcc9e2d51;
  const c2 = 0x1b873593;
  const len = bytes.length;
  const nblocks = len >>> 2;
  let hash = seed >>> 0;

  for (let i = 0; i < nblocks; i++) {
    const o = i << 2;
    let k1 = (bytes[o] | (bytes[o + 1] << 8) | (bytes[o + 2] << 16) | (bytes[o + 3] << 24)) >>> 0;
    k1 = Math.imul(k1, c1) >>> 0;
    k1 = rotl32(k1, 15);
    k1 = Math.imul(k1, c2) >>> 0;
    hash = (hash ^ k1) >>> 0;
    hash = rotl32(hash, 13);
    hash = (Math.imul(hash, 5) + 0xe6546b64) >>> 0;
  }

  const tail = nblocks << 2;
  let k1 = 0;
  switch (len & 3) {
    case 3:
      k1 ^= bytes[tail + 2] << 16;
      // falls through
    case 2:
      k1 ^= bytes[tail + 1] << 8;
      // falls through
    case 1:
      k1 ^= bytes[tail];
      k1 = Math.imul(k1, c1) >>> 0;
      k1 = rotl32(k1, 15);
      k1 = Math.imul(k1, c2) >>> 0;
      hash = (hash ^ k1) >>> 0;
  }

  hash = (hash ^ len) >>> 0;
  hash = (hash ^ (hash >>> 16)) >>> 0;
  hash = Math.imul(hash, 0x85ebca6b) >>> 0;
  hash = (hash ^ (hash >>> 13)) >>> 0;
  hash = Math.imul(hash, 0xc2b2ae35) >>> 0;
  hash = (hash ^ (hash >>> 16)) >>> 0;
  return hash >>> 0;
}

export interface BloomPathQuery {
  hash0: number;
  hash1: number;
  isAscii: boolean;
}

export function prepareBloomPathQuery(path: string): BloomPathQuery {
  const normalized = path.replace(/^\/+|\/+$/g, '');
  const bytes = textEncoder.encode(normalized);
  let isAscii = true;
  for (let i = 0; i < bytes.length; i++) {
    if (bytes[i] >= 0x80) {
      isAscii = false;
      break;
    }
  }
  return {
    hash0: murmur3SeededV2(BLOOM_SEED_0, bytes),
    hash1: murmur3SeededV2(BLOOM_SEED_1, bytes),
    isAscii,
  };
}

interface ParsedGraphLayer {
  hashLen: 20 | 32;
  cdatEntrySize: number;
  baseCount: number;
  commitCount: number;
  numBaseGraphs: number;
  bytes: Uint8Array;
  view: DataView;
  oidfStart: number;
  oidlStart: number;
  cdatStart: number;
  edgeStart: number;
  edgeLength: number;
  baseStart: number;
  baseLength: number;
  bidxStart: number;
  bdatStart: number;
  bdatLength: number;
  bloomHashVersion: number;
  bloomNumHashes: number;
}

function readUint64AsSafeNumber(view: DataView, offset: number): number {
  const hi = view.getUint32(offset);
  const lo = view.getUint32(offset + 4);
  const value = hi * 0x100000000 + lo;
  if (!Number.isSafeInteger(value)) {
    throw new Error('Commit-graph offset exceeds safe integer range');
  }
  return value;
}

function parseGraphLayer(bytes: Uint8Array, baseCount: number): ParsedGraphLayer | null {
  if (bytes.byteLength < 8 + 12 + 20) return null;
  const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);

  if (view.getUint32(0) !== CGPH_MAGIC) return null;
  const version = bytes[4];
  const hashVersion = bytes[5];
  const numChunks = bytes[6];
  const numBaseGraphs = bytes[7];
  if (version !== 1 || (hashVersion !== 1 && hashVersion !== 2) || numChunks === 0) return null;

  const hashLen: 20 | 32 = hashVersion === 2 ? 32 : 20;
  const cdatEntrySize = hashLen + 16;
  const tocEnd = 8 + (numChunks + 1) * 12;
  if (tocEnd > bytes.byteLength - hashLen) return null;

  let oidfStart = -1;
  let oidfLength = 0;
  let oidlStart = -1;
  let oidlLength = 0;
  let cdatStart = -1;
  let cdatLength = 0;
  let edgeStart = -1;
  let edgeLength = 0;
  let baseStart = -1;
  let baseLength = 0;
  let bidxStart = -1;
  let bidxLength = 0;
  let bdatStart = -1;
  let bdatLength = 0;

  for (let i = 0; i < numChunks; i++) {
    const entryOffset = 8 + i * 12;
    const chunkId = view.getUint32(entryOffset);
    const start = readUint64AsSafeNumber(view, entryOffset + 4);
    const end = readUint64AsSafeNumber(view, entryOffset + 12 + 4);
    if (start < tocEnd || end < start || end > bytes.byteLength - hashLen) return null;
    const length = end - start;
    switch (chunkId) {
      case CHUNK_OIDF:
        oidfStart = start;
        oidfLength = length;
        break;
      case CHUNK_OIDL:
        oidlStart = start;
        oidlLength = length;
        break;
      case CHUNK_CDAT:
        cdatStart = start;
        cdatLength = length;
        break;
      case CHUNK_EDGE:
        edgeStart = start;
        edgeLength = length;
        break;
      case CHUNK_BASE:
        baseStart = start;
        baseLength = length;
        break;
      case CHUNK_BIDX:
        bidxStart = start;
        bidxLength = length;
        break;
      case CHUNK_BDAT:
        bdatStart = start;
        bdatLength = length;
        break;
    }
  }

  if (oidfStart < 0 || oidfLength !== 1024 || oidlStart < 0 || cdatStart < 0) return null;
  const commitCount = view.getUint32(oidfStart + 255 * 4);
  if (oidlLength < commitCount * hashLen || cdatLength < commitCount * cdatEntrySize) return null;
  if (numBaseGraphs > 0 && (baseStart < 0 || baseLength < numBaseGraphs * hashLen)) return null;

  let bloomHashVersion = 0;
  let bloomNumHashes = 0;
  if (bidxStart >= 0 && bdatStart >= 0 && bidxLength >= commitCount * 4 && bdatLength >= 12) {
    const hv = view.getUint32(bdatStart);
    const nh = view.getUint32(bdatStart + 4);
    if ((hv === 1 || hv === 2) && nh > 0 && nh <= 32) {
      bloomHashVersion = hv;
      bloomNumHashes = nh;
    }
  }

  return {
    hashLen,
    cdatEntrySize,
    baseCount,
    commitCount,
    numBaseGraphs,
    bytes,
    view,
    oidfStart,
    oidlStart,
    cdatStart,
    edgeStart,
    edgeLength,
    baseStart,
    baseLength,
    bidxStart,
    bdatStart,
    bdatLength,
    bloomHashVersion,
    bloomNumHashes,
  };
}

export class CommitGraph {
  readonly layers: ParsedGraphLayer[];
  readonly totalCommits: number;
  readonly hasBloomFilters: boolean;
  readonly hashLen: 20 | 32;

  constructor(layers: ParsedGraphLayer[]) {
    this.layers = layers;
    const last = layers[layers.length - 1];
    this.totalCommits = last ? last.baseCount + last.commitCount : 0;
    this.hasBloomFilters = layers.some(layer => layer.bloomHashVersion > 0);
    this.hashLen = layers[0]?.hashLen ?? 20;
  }

  private findLayerForGlobalIndex(index: number): ParsedGraphLayer | null {
    if (index < 0 || index >= this.totalCommits) return null;
    for (let i = this.layers.length - 1; i >= 0; i--) {
      const layer = this.layers[i];
      if (index >= layer.baseCount) return layer;
    }
    return null;
  }

  findIndexByBytes(hash: Uint8Array): number {
    if (hash.length !== this.hashLen) return -1;
    const prefix = hash[0];
    for (let l = this.layers.length - 1; l >= 0; l--) {
      const layer = this.layers[l];
      const hLen = layer.hashLen;
      let lo = prefix === 0 ? 0 : layer.view.getUint32(layer.oidfStart + (prefix - 1) * 4);
      let hi = layer.view.getUint32(layer.oidfStart + prefix * 4);
      while (lo < hi) {
        const mid = (lo + hi) >>> 1;
        const start = layer.oidlStart + mid * hLen;
        let diff = 0;
        for (let i = 0; i < hLen && diff === 0; i++) {
          diff = layer.bytes[start + i] - hash[i];
        }
        if (diff === 0) return layer.baseCount + mid;
        if (diff < 0) lo = mid + 1;
        else hi = mid;
      }
    }
    return -1;
  }

  findIndex(oidHex: string): number {
    if (oidHex.length !== this.hashLen * 2) return -1;
    try {
      return this.findIndexByBytes(fromHex(oidHex));
    } catch {
      return -1;
    }
  }

  getOidHex(index: number): string {
    const layer = this.findLayerForGlobalIndex(index);
    if (!layer) throw new Error(`Invalid commit-graph index ${index}`);
    const local = index - layer.baseCount;
    return bytesToHex(layer.bytes, layer.oidlStart + local * layer.hashLen, layer.hashLen);
  }

  getTreeHex(index: number): string {
    const layer = this.findLayerForGlobalIndex(index);
    if (!layer) throw new Error(`Invalid commit-graph index ${index}`);
    const local = index - layer.baseCount;
    return bytesToHex(layer.bytes, layer.cdatStart + local * layer.cdatEntrySize, layer.hashLen);
  }

  getParents(index: number): number[] {
    const layer = this.findLayerForGlobalIndex(index);
    if (!layer) return [];
    const local = index - layer.baseCount;
    const cdatPos = layer.cdatStart + local * layer.cdatEntrySize;
    const p1 = layer.view.getUint32(cdatPos + layer.hashLen);
    if (p1 === PARENT_NONE || p1 >= this.totalCommits) return [];
    const p2 = layer.view.getUint32(cdatPos + layer.hashLen + 4);
    if (p2 === PARENT_NONE) return [p1];
    if ((p2 & EXTRA_EDGE_BIT) === 0) return p2 < this.totalCommits ? [p1, p2] : [p1];

    const parents = [p1];
    if (layer.edgeStart < 0) return parents;
    let edgeOffset = (p2 & 0x7fffffff) * 4;
    while (edgeOffset + 4 <= layer.edgeLength) {
      const value = layer.view.getUint32(layer.edgeStart + edgeOffset);
      const parentIdx = value & 0x7fffffff;
      if (parentIdx < this.totalCommits) parents.push(parentIdx);
      if ((value & LAST_EDGE_BIT) !== 0) break;
      edgeOffset += 4;
    }
    return parents;
  }

  getCommitTime(index: number): number {
    const layer = this.findLayerForGlobalIndex(index);
    if (!layer) return 0;
    const local = index - layer.baseCount;
    const cdatPos = layer.cdatStart + local * layer.cdatEntrySize;
    const hi = layer.view.getUint32(cdatPos + layer.hashLen + 8);
    const lo = layer.view.getUint32(cdatPos + layer.hashLen + 12);
    return (hi & 0x03) * 0x100000000 + lo;
  }

  maybePathChangedFromFirstParent(index: number, query: BloomPathQuery): boolean {
    const layer = this.findLayerForGlobalIndex(index);
    if (!layer || layer.bloomHashVersion === 0) return true;
    if (layer.bloomHashVersion === 1 && !query.isAscii) return true;

    const local = index - layer.baseCount;
    const endOffset = layer.view.getUint32(layer.bidxStart + local * 4);
    const startOffset = local === 0 ? 0 : layer.view.getUint32(layer.bidxStart + (local - 1) * 4);
    const filterLen = endOffset - startOffset;
    const dataStart = layer.bdatStart + 12 + startOffset;
    if (filterLen <= 0 || dataStart + filterLen > layer.bdatStart + layer.bdatLength) {
      return true;
    }
    if (filterLen === 1) {
      const sentinel = layer.bytes[dataStart];
      if (sentinel === 0x00) return false;
      if (sentinel === 0xff) return true;
    }

    const numBits = filterLen * 8;
    for (let i = 0; i < layer.bloomNumHashes; i++) {
      const hashPos = ((query.hash0 + Math.imul(i, query.hash1)) >>> 0) % numBits;
      const byteVal = layer.bytes[dataStart + (hashPos >>> 3)];
      if ((byteVal & (1 << (hashPos & 7))) === 0) {
        return false;
      }
    }
    return true;
  }
}

export function parseCommitGraphChainBytes(
  layerBytesList: Uint8Array[],
  expectedBaseHashes?: string[],
): CommitGraph | null {
  if (layerBytesList.length === 0) return null;
  const layers: ParsedGraphLayer[] = [];
  let baseCount = 0;
  let expectedHashLen: 20 | 32 | null = null;

  for (let i = 0; i < layerBytesList.length; i++) {
    const layer = parseGraphLayer(layerBytesList[i], baseCount);
    if (!layer) return null;
    if (expectedHashLen !== null && layer.hashLen !== expectedHashLen) return null;
    expectedHashLen = layer.hashLen;
    if (layer.numBaseGraphs !== i) return null;
    if (expectedBaseHashes && i > 0) {
      for (let b = 0; b < i; b++) {
        const recorded = bytesToHex(layer.bytes, layer.baseStart + b * layer.hashLen, layer.hashLen);
        if (recorded !== expectedBaseHashes[b]) return null;
      }
    }
    layers.push(layer);
    baseCount += layer.commitCount;
  }

  return new CommitGraph(layers);
}

const commitGraphCache = new LRUCache<string, Promise<CommitGraph | null>>(16);
const objectsInfoDirCache = new LRUCache<string, Promise<Map<string, TreeEntry>>>(64);

function listObjectsInfoDir(
  tree: GitTreeReader,
  gitDirCid: CID,
): Promise<Map<string, TreeEntry>> {
  const key = gitDirCacheKey(gitDirCid);
  let pending = objectsInfoDirCache.get(key);
  if (!pending) {
    pending = (async () => {
      const infoDir = await tree.resolvePath(gitDirCid, 'objects/info');
      if (infoDir?.type !== LinkType.Dir) return new Map<string, TreeEntry>();
      const entries = await tree.listDirectory(infoDir.cid);
      return new Map(entries.map(entry => [entry.name, entry]));
    })();
    objectsInfoDirCache.set(key, pending);
    pending.catch(() => objectsInfoDirCache.delete(key));
  }
  return pending;
}

export async function hasCommitGraph(tree: GitTreeReader, rootCid: CID): Promise<boolean> {
  const gitDir = await tree.resolvePath(rootCid, '.git');
  if (gitDir?.type !== LinkType.Dir) return false;
  const infoEntries = await listObjectsInfoDir(tree, gitDir.cid);
  const split = infoEntries.get('commit-graphs');
  if (split?.type === LinkType.Dir) return true;
  const single = infoEntries.get('commit-graph');
  return !!single && single.type !== LinkType.Dir;
}

async function readGraphEntryBytes(
  tree: GitTreeReader,
  entry: TreeEntry,
): Promise<Uint8Array | null> {
  if (entry.size > 256 * 1024) {
    return readFileSpan(tree, entry, 0, entry.size);
  }
  return tree.readFile(entry.cid);
}

async function loadSplitCommitGraph(
  tree: GitTreeReader,
  splitDirCid: CID,
): Promise<CommitGraph | null> {
  const entries = await tree.listDirectory(splitDirCid);
  const byName = new Map(entries.map(entry => [entry.name, entry]));
  const chainEntry = byName.get('commit-graph-chain');
  if (!chainEntry || chainEntry.type === LinkType.Dir) return null;

  const chainBytes = await tree.readFile(chainEntry.cid);
  if (!chainBytes) return null;
  const hashes = textDecoder
    .decode(chainBytes)
    .split(/\r?\n/)
    .map(line => line.trim().toLowerCase())
    .filter(Boolean);
  if (
    hashes.length === 0 ||
    hashes.some(hash => !/^(?:[0-9a-f]{40}|[0-9a-f]{64})$/.test(hash)) ||
    hashes.some(hash => hash.length !== hashes[0].length)
  ) {
    return null;
  }

  const layerEntries: TreeEntry[] = [];
  for (const hash of hashes) {
    const entry = byName.get(`graph-${hash}.graph`);
    if (!entry || entry.type === LinkType.Dir) return null;
    layerEntries.push(entry);
  }

  const layerBytesList = await Promise.all(layerEntries.map(entry => readGraphEntryBytes(tree, entry)));
  if (layerBytesList.some(bytes => !bytes)) return null;
  return parseCommitGraphChainBytes(layerBytesList as Uint8Array[], hashes);
}

async function loadCommitGraphUncached(
  tree: GitTreeReader,
  gitDirCid: CID,
): Promise<CommitGraph | null> {
  try {
    const infoEntries = await listObjectsInfoDir(tree, gitDirCid);
    const splitDir = infoEntries.get('commit-graphs');
    if (splitDir?.type === LinkType.Dir) {
      const splitGraph = await loadSplitCommitGraph(tree, splitDir.cid);
      if (splitGraph) return splitGraph;
    }

    const singleEntry = infoEntries.get('commit-graph');
    if (singleEntry && singleEntry.type !== LinkType.Dir) {
      const bytes = await readGraphEntryBytes(tree, singleEntry);
      if (bytes) {
        return parseCommitGraphChainBytes([bytes]);
      }
    }
    return null;
  } catch {
    return null;
  }
}

export function loadCommitGraph(
  tree: GitTreeReader,
  gitDirCid: CID,
): Promise<CommitGraph | null> {
  const key = gitDirCacheKey(gitDirCid);
  const cached = commitGraphCache.get(key);
  if (cached) return cached;

  const pending = loadCommitGraphUncached(tree, gitDirCid);
  commitGraphCache.set(key, pending);
  void pending.then(graph => {
    if (!graph && commitGraphCache.get(key) === pending) {
      commitGraphCache.delete(key);
    }
  });
  return pending;
}
