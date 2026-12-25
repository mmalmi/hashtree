/**
 * Tree reading operations
 */

import { Store, Hash, TreeNode, LinkType, toHex, CID, cid } from '../types.js';
import { decodeTreeNode, tryDecodeTreeNode, getNodeType } from '../codec.js';
import { decryptObject, encryptionMode, isCompressedMode } from '../encryption.js';
import { loadBlock } from './loadBlock.js';
import { LinkReadAhead, ReadLimiter, planAllLinks, planRangeLinks } from './readAhead.js';
import {
  decryptRootNodeOrBlob,
  ensureWithinLimit,
  isDirectoryLikeNode,
  isInternalDirectoryLink,
  normalizeMaxBytes,
  type ReadState,
} from './readSupport.js';

export interface TreeEntry {
  name: string;
  cid: CID;
  size: number;
  type: LinkType;
  meta?: Record<string, unknown>;
}

export interface ReadOptions {
  /** Maximum plaintext bytes to return before throwing */
  maxBytes?: number;
}

/**
 * Get raw data by hash
 */
export async function getBlob(store: Store, hash: Hash): Promise<Uint8Array | null> {
  return store.get(hash);
}

/**
 * Get and decode a tree node
 */
export async function getTreeNode(store: Store, hash: Hash, key?: Uint8Array): Promise<TreeNode | null> {
  if (key && isCompressedMode(encryptionMode(key))) return null;
  const stored = await store.get(hash);
  if (!stored) return null;
  const data = await decryptRootNodeOrBlob(stored, key);
  return tryDecodeTreeNode(data);
}

/**
 * Get the type of a chunk by hash: File, Dir, or Blob
 */
export async function getType(store: Store, hash: Hash): Promise<LinkType> {
  if (!hash) return LinkType.Blob;
  const data = await store.get(hash);
  if (!data) return LinkType.Blob;
  return getNodeType(data);
}

/**
 * Check if hash points to a directory (tree with named links)
 */
export async function isDirectory(store: Store, hash: Hash): Promise<boolean> {
  if (!hash) return false;
  const data = await store.get(hash);
  if (!data) return false;
  const node = tryDecodeTreeNode(data);
  return isDirectoryLikeNode(node);
}

/**
 * Read a complete file (reassemble chunks if needed)
 */
export async function readFile(
  store: Store,
  hash: Hash,
  options: ReadOptions = {},
  key?: Uint8Array
): Promise<Uint8Array | null> {
  if (!hash) return null;
  const maxBytes = normalizeMaxBytes(options.maxBytes);

  const stored = await store.get(hash);
  if (!stored) return null;
  const data = await decryptRootNodeOrBlob(stored, key);

  const node = key && isCompressedMode(encryptionMode(key)) ? null : tryDecodeTreeNode(data);
  if (!node) {
    ensureWithinLimit(maxBytes, data.length);
    return data;
  }

  const declaredSize = node.links.reduce((sum, link) => sum + (link.size ?? 0), 0);
  ensureWithinLimit(maxBytes, declaredSize);

  return assembleChunks(store, node, { maxBytes, bytesRead: 0 });
}

async function assembleChunks(
  store: Store,
  node: TreeNode,
  state: ReadState = { bytesRead: 0 },
  limiter: ReadLimiter = new ReadLimiter()
): Promise<Uint8Array> {
  const parts: Uint8Array[] = [];
  const budget = state.maxBytes === undefined ? undefined : state.maxBytes - state.bytesRead;
  const readAhead = new LinkReadAhead(store, node.links, planAllLinks(node.links, budget), limiter);

  try {
    for (let index = 0; index < node.links.length; index++) {
      const link = node.links[index];
      ensureWithinLimit(state.maxBytes, state.bytesRead + (link.size ?? 0));

      const stored = await readAhead.get(index);
      if (!stored) {
        throw new Error(`Missing chunk: ${toHex(link.hash)}`);
      }
      const childData = link.key
        ? await decryptObject(
          stored,
          link.key,
          link.type === LinkType.Blob ? { expectedSize: link.size } : undefined
        )
        : stored;

      if (link.type !== LinkType.Blob) {
        // Intermediate tree node - decode and recurse
        const childNode = decodeTreeNode(childData);
        parts.push(await assembleChunks(store, childNode, state, limiter));
      } else {
        // Leaf chunk - raw blob
        ensureWithinLimit(state.maxBytes, state.bytesRead + childData.length);
        state.bytesRead += childData.length;
        parts.push(childData);
      }
    }
  } finally {
    readAhead.close();
  }

  return concatParts(parts);
}

function concatParts(parts: Uint8Array[]): Uint8Array {
  const totalLength = parts.reduce((sum, p) => sum + p.length, 0);
  const result = new Uint8Array(totalLength);
  let offset = 0;
  for (const part of parts) {
    result.set(part, offset);
    offset += part.length;
  }

  return result;
}

export interface StreamOptions {
  /** Byte offset to start streaming from (default: 0) */
  offset?: number;
  /** Number of chunks to prefetch ahead (default: 1 = no prefetch) */
  prefetch?: number;
}

/**
 * Read a file with streaming
 * Supports prefetching for better network performance
 */
export async function* readFileStream(
  store: Store,
  hash: Hash,
  options: StreamOptions = {},
  key?: Uint8Array
): AsyncGenerator<Uint8Array> {
  const { offset = 0, prefetch = 1 } = options;

  const stored = await store.get(hash);
  if (!stored) return;
  const data = await decryptRootNodeOrBlob(stored, key);

  const node = key && isCompressedMode(encryptionMode(key)) ? null : tryDecodeTreeNode(data);
  if (!node) {
    if (offset >= data.length) return;
    yield offset > 0 ? data.slice(offset) : data;
    return;
  }

  yield* streamChunksWithOffset(store, node, offset, prefetch);
}

/**
 * Stream chunks starting from an offset with prefetching
 * Uses link.size to efficiently skip chunks before offset
 * Prefetches N chunks ahead for better network performance
 */
async function* streamChunksWithOffset(
  store: Store,
  node: TreeNode,
  offset: number,
  prefetch: number = 1
): AsyncGenerator<Uint8Array> {
  let position = 0;

  // Find first link index that we need (skip those before offset)
  let startIdx = 0;
  for (let i = 0; i < node.links.length; i++) {
    const linkSize = node.links[i].size ?? 0;
    if (linkSize > 0 && position + linkSize <= offset) {
      position += linkSize;
      startIdx = i + 1;
    } else {
      break;
    }
  }

  // Build list of links to process
  const linksToProcess = node.links.slice(startIdx);
  if (linksToProcess.length === 0) return;

  // Prefetch queue: array of { promise, link, position }
  type PrefetchEntry = {
    promise: Promise<Uint8Array | null>;
    link: typeof node.links[0];
    position: number;
  };
  const prefetchQueue: PrefetchEntry[] = [];

  // Start initial prefetch
  let prefetchPosition = position;
  for (let i = 0; i < Math.min(prefetch, linksToProcess.length); i++) {
    const link = linksToProcess[i];
    prefetchQueue.push({
      promise: store.get(link.hash),
      link,
      position: prefetchPosition,
    });
    prefetchPosition += link.size ?? 0;
  }

  // Process links
  let nextPrefetchIdx = prefetch;
  for (const link of linksToProcess) {
    // Get data from prefetch queue (should be first item)
    const entry = prefetchQueue.shift();
    if (!entry) {
      throw new Error('Prefetch queue empty unexpectedly');
    }

    const stored = await entry.promise;
    if (!stored) {
      throw new Error(`Missing chunk: ${toHex(link.hash)}`);
    }
    const childData = link.key
      ? await decryptObject(
        stored,
        link.key,
        link.type === LinkType.Blob ? { expectedSize: link.size } : undefined
      )
      : stored;

    // Start prefetching next chunk
    if (nextPrefetchIdx < linksToProcess.length) {
      const nextLink = linksToProcess[nextPrefetchIdx];
      prefetchQueue.push({
        promise: store.get(nextLink.hash),
        link: nextLink,
        position: prefetchPosition,
      });
      prefetchPosition += nextLink.size ?? 0;
      nextPrefetchIdx++;
    }

    if (link.type !== LinkType.Blob) {
      // Intermediate tree node - decode and recurse with prefetch
      const childNode = decodeTreeNode(childData);
      const childOffset = Math.max(0, offset - entry.position);
      yield* streamChunksWithOffset(store, childNode, childOffset, prefetch);
      position = entry.position + (link.size ?? 0);
    } else {
      // Leaf chunk - raw blob
      const chunkStart = entry.position;
      const chunkEnd = entry.position + childData.length;
      position = chunkEnd;

      if (chunkEnd <= offset) {
        // Entire chunk is before offset, skip
        continue;
      }

      if (chunkStart >= offset) {
        // Entire chunk is after offset, yield all
        yield childData;
      } else {
        // Partial chunk - slice from offset
        const sliceStart = offset - chunkStart;
        yield childData.slice(sliceStart);
      }
    }
  }
}

/**
 * Read a range of bytes from a file
 */
export async function readFileRange(
  store: Store,
  hash: Hash,
  start: number,
  end?: number,
  key?: Uint8Array
): Promise<Uint8Array | null> {
  const stored = await store.get(hash);
  if (!stored) return null;
  const data = await decryptRootNodeOrBlob(stored, key);

  const node = key && isCompressedMode(encryptionMode(key)) ? null : tryDecodeTreeNode(data);
  if (!node) {
    // Single blob
    if (start >= data.length) return new Uint8Array(0);
    const actualEnd = end !== undefined ? Math.min(end, data.length) : data.length;
    return data.slice(start, actualEnd);
  }

  return readRangeFromNode(store, node, start, end);
}

async function readRangeFromNode(
  store: Store,
  node: TreeNode,
  start: number,
  end?: number,
  limiter: ReadLimiter = new ReadLimiter()
): Promise<Uint8Array> {
  const parts: Uint8Array[] = [];
  let position = 0;
  let bytesCollected = 0;
  const maxBytes = end !== undefined ? end - start : Infinity;
  const readAhead = new LinkReadAhead(store, node.links, planRangeLinks(node.links, start, end), limiter);

  try {
    for (let index = 0; index < node.links.length; index++) {
      const link = node.links[index];
      if (bytesCollected >= maxBytes) break;

      const linkSize = link.size ?? 0;

      // Skip chunks entirely before start
      if (linkSize > 0 && position + linkSize <= start) {
        position += linkSize;
        continue;
      }

      const stored = await readAhead.get(index);
      if (!stored) {
        throw new Error(`Missing chunk: ${toHex(link.hash)}`);
      }
      const childData = link.key
        ? await decryptObject(
          stored,
          link.key,
          link.type === LinkType.Blob ? { expectedSize: link.size } : undefined
        )
        : stored;

      if (link.type !== LinkType.Blob) {
        // Intermediate tree node - decode and recurse
        const childNode = decodeTreeNode(childData);
        const childStart = Math.max(0, start - position);
        const childEnd = end !== undefined ? end - position : undefined;
        const childData2 = await readRangeFromNode(store, childNode, childStart, childEnd, limiter);
        if (childData2.length > 0) {
          const take = Math.min(childData2.length, maxBytes - bytesCollected);
          parts.push(childData2.slice(0, take));
          bytesCollected += take;
        }
        position += linkSize;
      } else {
        // Leaf chunk - raw blob
        const chunkStart = position;
        const chunkEnd = position + childData.length;
        position = chunkEnd;

        if (chunkEnd <= start) {
          continue;
        }

        // Calculate slice bounds within this chunk
        const sliceStart = Math.max(0, start - chunkStart);
        const sliceEnd = end !== undefined
          ? Math.min(childData.length, end - chunkStart)
          : childData.length;

        if (sliceStart < sliceEnd) {
          const take = Math.min(sliceEnd - sliceStart, maxBytes - bytesCollected);
          parts.push(childData.slice(sliceStart, sliceStart + take));
          bytesCollected += take;
        }
      }
    }
  } finally {
    readAhead.close();
  }

  return concatParts(parts);
}

/**
 * Get directory node, handling historical byte-chunked directories.
 *
 * Historical large directories were encoded as one directory blob and then
 * chunked as a file. Those chunks are assembled first, then decoded as a
 * TreeNode.
 *
 * Waits for the directory block to become available — never returns null
 * because data isn't local yet. Returns null only when the block has loaded
 * and turned out not to be a directory.
 */
async function getDirectoryNode(
  store: Store,
  hash: Hash,
  signal?: AbortSignal,
  key?: Uint8Array
): Promise<TreeNode | null> {
  const data = await decryptRootNodeOrBlob(await loadBlock(store, hash, signal), key);

  const node = tryDecodeTreeNode(data);
  if (!node) {
    return null; // Not a tree node at all
  }

  // Check if it's a directory-like node vs chunked blob.
  if (isDirectoryLikeNode(node)) {
    return node;
  }

  // It's a chunked blob - could be a chunked directory
  // Assemble the chunks and check if result is a directory
  const assembled = await assembleChunks(store, node);

  const assembledNode = tryDecodeTreeNode(assembled);
  if (isDirectoryLikeNode(assembledNode)) {
    return assembledNode;
  }

  return null; // Not a directory
}

/**
 * List directory entries.
 *
 * Handles regular directories, canonical fanout directories, and historical
 * byte-chunked directory blobs.
 *
 * Waits for the directory block to load. Returns `[]` only for a genuinely
 * empty directory (or when the loaded block isn't a directory). Pass a
 * signal to bound the wait.
 */
export async function listDirectory(
  store: Store,
  hash: Hash,
  signal?: AbortSignal,
  key?: Uint8Array
): Promise<TreeEntry[]> {
  const node = await getDirectoryNode(store, hash, signal, key);
  if (!node) return [];

  const entries: TreeEntry[] = [];

  for (const link of node.links) {
    if (isInternalDirectoryLink(node, link)) {
      entries.push(...await listDirectory(store, link.hash, signal, link.key));
      continue;
    }

    if (link.name === undefined) continue; // Skip unnamed links (shouldn't happen in directories)

    entries.push({
      name: link.name,
      cid: cid(link.hash, link.key),
      size: link.size,
      type: link.type,
      meta: link.meta,
    });
  }

  return entries;
}

/**
 * Resolve a path within a tree.
 *
 * Handles canonical fanout directories and historical byte-chunked directories.
 *
 * Waits for each directory block in the path to load. Returns null only
 * when an entry is missing from a successfully-loaded directory listing —
 * never because of a transient sync delay.
 */
export async function resolvePath(
  store: Store,
  rootHash: Hash,
  path: string,
  signal?: AbortSignal
): Promise<Hash | null> {
  const parts = path.split('/').filter(p => p.length > 0);

  let current = cid(rootHash);

  for (const part of parts) {
    const entries = await listDirectory(store, current.hash, signal, current.key);
    const entry = entries.find(e => e.name === part);
    if (!entry) return null;

    current = entry.cid;
  }

  return current.hash;
}

/**
 * Get total size of a tree
 */
export async function getSize(store: Store, hash: Hash): Promise<number> {
  const data = await store.get(hash);
  if (!data) return 0;

  const node = tryDecodeTreeNode(data);
  if (!node) {
    return data.length;
  }

  let total = 0;
  for (const link of node.links) {
    total += link.size;
  }
  return total;
}

/**
 * Walk entire tree depth-first
 *
 * Handles canonical fanout directories and historical byte-chunked directories.
 */
export async function* walk(
  store: Store,
  hash: Hash,
  path: string = ''
): AsyncGenerator<{ path: string; hash: Hash; type: LinkType; size?: number }> {
  const data = await store.get(hash);
  if (!data) return;

  // Check if it's a directory
  const dirNode = await getDirectoryNode(store, hash);
  if (dirNode) {
    const entries = await listDirectory(store, hash);
    const dirSize = entries.reduce((sum, entry) => sum + entry.size, 0);
    yield { path, hash, type: LinkType.Dir, size: dirSize };

    for (const entry of entries) {
      const childPath = path ? `${path}/${entry.name}` : entry.name;
      yield* walk(store, entry.cid.hash, childPath);
    }
    return;
  }

  // Not a directory - could be a file (single blob or chunked)
  const node = tryDecodeTreeNode(data);
  if (!node) {
    // Single blob file
    yield { path, hash, type: LinkType.Blob, size: data.length };
    return;
  }

  // Chunked file - sum link sizes
  const fileSize = node.links.reduce((sum, l) => sum + l.size, 0);
  yield { path, hash, type: LinkType.File, size: fileSize };
}
