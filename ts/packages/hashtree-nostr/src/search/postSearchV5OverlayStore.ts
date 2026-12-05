import { DEFAULT_MAX_LINKS, HashTree, LinkType, hashEquals, nhashDecode, nhashEncode, sha256,
  toHex, tryDecodeTreeNode, type CID, type Store, type TreeEntry } from '@hashtree/core';
import { POST_SEARCH_V5_PACKED_PAGE_FORMAT, POST_SEARCH_V5_PACKED_PAGE_HEADER_BYTES,
  POST_SEARCH_V5_PACKED_PAGE_MAX_BYTES, POST_SEARCH_V5_PACKED_PAGE_MAX_ENTRIES,
  postSearchV5PackedPageEntryByteLength, readPostSearchV5PackedPage,
  writePostSearchV5PackedPage, type PostSearchV5PackedPageEntry } from '@hashtree/index';
import { POST_SEARCH_V5_VISIBILITY_OVERLAY_FORMAT, serializePostSearchV5VisibilityOverlay,
  type PostSearchV5CoordinateState,
  type PostSearchV5EventReference, type PostSearchV5ExactTombstone,
  type PostSearchV5VisibilityOverlay } from './postSearchV5Overlay.js';
import { normalizePostSearchV5OverlayBounds, parsePostSearchV5OverlayBounds,
  type PostSearchV5OverlayBounds } from './postSearchV5OverlayBounds.js';
export const POST_SEARCH_V5_OVERLAY_STORE_FORMAT =
  'iris-social/post-search-v5-overlay-store@1' as const;
export const POST_SEARCH_V5_OVERLAY_MANIFEST_MAX_BYTES = 1_048_576;
export const POST_SEARCH_V5_OVERLAY_MAX_PAGES = 8_192;
const MANIFEST_ENTRY = 'manifest.json';
const PAGE_ENTRY_PREFIX = 'page-';
const EMPTY_PAGE_KEY = '~empty';
const EMPTY_PAGE_VALUE = 'visibility-overlay';
const ADDRESSABLE_POST_KIND = 30_023;
const PAGE_READ_CONCURRENCY = 16;
const HEX_64 = /^[0-9a-f]{64}$/;
const MIN_PACKED_PAGE_BYTES = POST_SEARCH_V5_PACKED_PAGE_HEADER_BYTES
  + postSearchV5PackedPageEntryByteLength('x', '');
const encoder = new TextEncoder();
const decoder = new TextDecoder('utf-8', { fatal: true });
export interface PostSearchV5OverlayPageDescriptor {
  root: string; entryCount: number; byteLength: number;
}
export interface PostSearchV5OverlayStoreManifest {
  format: typeof POST_SEARCH_V5_OVERLAY_STORE_FORMAT;
  overlayFormat: typeof POST_SEARCH_V5_VISIBILITY_OVERLAY_FORMAT;
  packedPageFormat: typeof POST_SEARCH_V5_PACKED_PAGE_FORMAT;
  bounds: PostSearchV5OverlayBounds; maxPageBytes: number;
  exactTombstoneCount: number; coordinateStateCount: number;
  addressWinnerCount: number; addressDeletionCount: number;
  pageCount: number; reachableNodeCount: number;
  pages: PostSearchV5OverlayPageDescriptor[];
}
export interface PostSearchV5WrittenVisibilityOverlay {
  root: CID; exactTombstoneCount: number; coordinateStateCount: number;
  addressWinnerCount: number; addressDeletionCount: number;
  pageCount: number; reachableNodeCount: number;
}
export interface PostSearchV5ReadVisibilityOverlay
  extends PostSearchV5WrittenVisibilityOverlay {
  overlay: PostSearchV5VisibilityOverlay; manifest: PostSearchV5OverlayStoreManifest;
}
export type PostSearchV5OverlayStoreExpected =
  Partial<Omit<PostSearchV5WrittenVisibilityOverlay, 'root'>>;
export interface PostSearchV5OverlayStoreWriteOptions {
  maxPageBytes?: number;
}
type VisibilityRecord = PostSearchV5PackedPageEntry;

export async function writePostSearchV5VisibilityOverlay(
  store: Store,
  overlay: PostSearchV5VisibilityOverlay,
  options: PostSearchV5OverlayStoreWriteOptions = {},
): Promise<PostSearchV5WrittenVisibilityOverlay> {
  const { bounds, addressWinnerCount, addressDeletionCount } = validateOverlayForWrite(overlay);
  const maxPageBytes = pageByteLimit(options.maxPageBytes);
  const pageBatches: Array<{ records: VisibilityRecord[]; expectedBytes: number }> = [];
  let pending: VisibilityRecord[] = [];
  let pendingBytes = POST_SEARCH_V5_PACKED_PAGE_HEADER_BYTES;
  const flush = (): void => {
    if (pending.length === 0) {
      return;
    }
    if (pageBatches.length >= POST_SEARCH_V5_OVERLAY_MAX_PAGES) {
      throw new Error('Post-search v5 visibility overlay exceeds its page-count bound');
    }
    pageBatches.push({ records: pending, expectedBytes: pendingBytes });
    pending = [];
    pendingBytes = POST_SEARCH_V5_PACKED_PAGE_HEADER_BYTES;
  };
  const append = (record: VisibilityRecord): void => {
    const recordBytes = packedEntryBytes(record);
    if (POST_SEARCH_V5_PACKED_PAGE_HEADER_BYTES + recordBytes > maxPageBytes) {
      throw new Error('Post-search v5 visibility record exceeds the configured page byte limit');
    }
    if (pending.length >= POST_SEARCH_V5_PACKED_PAGE_MAX_ENTRIES
      || pendingBytes + recordBytes > maxPageBytes) {
      flush();
    }
    pending.push(record);
    pendingBytes += recordBytes;
  };
  for (const state of overlay.coordinates) {
    append(coordinateRecord(state));
  }
  for (const tombstone of overlay.exactTombstones) {
    append(exactRecord(tombstone));
  }
  if (pending.length === 0 && pageBatches.length === 0) {
    append([EMPTY_PAGE_KEY, EMPTY_PAGE_VALUE]);
  }
  flush();

  const writtenPages = await Promise.all(pageBatches.map(async (batch) => {
    const written = await writePostSearchV5PackedPage(store, 'visibility', batch.records);
    if (written.byteLength !== batch.expectedBytes || written.byteLength > maxPageBytes) {
      throw new Error('Post-search v5 visibility page batching size is inconsistent');
    }
    return written;
  }));

  const pageDescriptors: PostSearchV5OverlayPageDescriptor[] = new Array(writtenPages.length);
  const pageEntries: TreeEntry[] = new Array(writtenPages.length);
  for (let index = 0; index < writtenPages.length; index += 1) {
    const written = writtenPages[index]!;
    pageDescriptors[index] = {
      root: nhashEncode(written.root),
      entryCount: written.entryCount,
      byteLength: written.byteLength,
    };
    pageEntries[index] = {
      name: pageEntryName(index),
      cid: written.root,
      size: written.byteLength,
      type: LinkType.File,
    };
  }

  const exactTombstoneCount = overlay.exactTombstones.length;
  const coordinateStateCount = overlay.coordinates.length;
  const pageCount = pageDescriptors.length;
  const reachableNodeCount = pageCount + 1
    + canonicalDirectoryNodeCount(pageCount + 1);
  const manifest: PostSearchV5OverlayStoreManifest = {
    format: POST_SEARCH_V5_OVERLAY_STORE_FORMAT,
    overlayFormat: POST_SEARCH_V5_VISIBILITY_OVERLAY_FORMAT,
    packedPageFormat: POST_SEARCH_V5_PACKED_PAGE_FORMAT,
    bounds,
    maxPageBytes,
    exactTombstoneCount,
    coordinateStateCount,
    addressWinnerCount,
    addressDeletionCount,
    pageCount,
    reachableNodeCount,
    pages: pageDescriptors,
  };
  const manifestBytes = encoder.encode(JSON.stringify(manifest));
  if (manifestBytes.length > POST_SEARCH_V5_OVERLAY_MANIFEST_MAX_BYTES) {
    throw new Error('Post-search v5 visibility overlay manifest exceeds its byte bound');
  }
  const manifestRoot = await writePublicBlock(store, manifestBytes);
  const tree = new HashTree({ store });
  const root = (await tree.putDirectory([{
    name: MANIFEST_ENTRY,
    cid: manifestRoot,
    size: manifestBytes.length,
    type: LinkType.File,
  }, ...pageEntries], { unencrypted: true })).cid;
  return {
    root,
    exactTombstoneCount,
    coordinateStateCount,
    addressWinnerCount,
    addressDeletionCount,
    pageCount,
    reachableNodeCount,
  };
}

export async function readPostSearchV5VisibilityOverlay(
  store: Store,
  root: CID,
  expected: PostSearchV5OverlayStoreExpected = {},
): Promise<PostSearchV5ReadVisibilityOverlay> {
  assertPublicCid(root, 'visibility overlay root');
  const visitedBlocks = new Set<string>();
  const entries = await readPublicDirectoryOnce(store, root, visitedBlocks);
  assertUniqueRootEntries(entries);
  const manifestEntry = entries.find((entry) => entry.name === MANIFEST_ENTRY);
  if (!manifestEntry || manifestEntry.type !== LinkType.File || manifestEntry.meta !== undefined) {
    throw new Error('Post-search v5 visibility overlay manifest link is missing or invalid');
  }
  assertPublicCid(manifestEntry.cid, 'visibility overlay manifest');
  const manifestBytes = await readPublicBlock(
    store,
    manifestEntry.cid,
    POST_SEARCH_V5_OVERLAY_MANIFEST_MAX_BYTES,
    'visibility overlay manifest',
  );
  visitedBlocks.add(toHex(manifestEntry.cid.hash));
  if (manifestEntry.size !== manifestBytes.length) {
    throw new Error('Post-search v5 visibility overlay manifest link size is inconsistent');
  }
  const manifestText = decodeUtf8(manifestBytes, 'visibility overlay manifest');
  const manifest = parsePostSearchV5OverlayStoreManifest(manifestText);
  const declaredPackedBytes = manifest.pages.reduce(
    (sum, page) => safeAdd(sum, page.byteLength),
    0,
  );
  if (declaredPackedBytes > manifest.bounds.maxSerializedBytes) {
    throw new Error('Post-search v5 visibility pages exceed the overlay byte budget');
  }
  if (entries.length !== manifest.pages.length + 1) {
    throw new Error('Post-search v5 visibility overlay root contains missing or unbound links');
  }
  const entriesByName = new Map<string, TreeEntry>();
  for (const entry of entries) {
    entriesByName.set(entry.name, entry);
  }
  const pageLinkCids: CID[] = new Array(manifest.pages.length);
  for (let pageIndex = 0; pageIndex < manifest.pages.length; pageIndex += 1) {
    const descriptor = manifest.pages[pageIndex]!;
    const name = pageEntryName(pageIndex);
    const entry = entriesByName.get(name);
    if (!entry || entry.type !== LinkType.File || entry.meta !== undefined
      || entry.size !== descriptor.byteLength
      || nhashEncode(entry.cid) !== descriptor.root) {
      throw new Error(`Post-search v5 visibility page link is missing or inconsistent: ${name}`);
    }
    assertPublicCid(entry.cid, `visibility page ${pageIndex}`);
    pageLinkCids[pageIndex] = entry.cid;
    visitedBlocks.add(toHex(entry.cid.hash));
  }
  if (entriesByName.size !== manifest.pages.length + 1) {
    throw new Error('Post-search v5 visibility overlay has an unbound root link');
  }

  const pages = await mapWithConcurrency(
    pageLinkCids,
    PAGE_READ_CONCURRENCY,
    async (pageCid) => await readPostSearchV5PackedPage(store, pageCid),
  );

  const exactTombstones: PostSearchV5ExactTombstone[] = [];
  const coordinates: PostSearchV5CoordinateState[] = [];
  let addressWinnerCount = 0;
  let addressDeletionCount = 0;
  let upperBoundJsonBytes = 400;
  let previousKey: string | null = null;
  let previousPage: { byteLength: number; entryCount: number } | null = null;
  let sawEmptyMarker = false;

  for (let pageIndex = 0; pageIndex < manifest.pages.length; pageIndex += 1) {
    const descriptor = manifest.pages[pageIndex]!;
    const name = pageEntryName(pageIndex);
    const page = pages[pageIndex]!;
    if (page.kind !== 'visibility' || page.entries.length !== descriptor.entryCount) {
      throw new Error(`Post-search v5 visibility page is corrupt: ${name}`);
    }
    let pageBytes = POST_SEARCH_V5_PACKED_PAGE_HEADER_BYTES;
    for (let i = 0; i < page.entries.length; i += 1) {
      pageBytes += packedEntryBytes(page.entries[i]!);
    }
    if (pageBytes !== descriptor.byteLength || pageBytes > manifest.maxPageBytes) {
      throw new Error(`Post-search v5 visibility page byte count is inconsistent: ${name}`);
    }
    const first = page.entries[0]!;
    if (previousPage
      && previousPage.entryCount < POST_SEARCH_V5_PACKED_PAGE_MAX_ENTRIES
      && previousPage.byteLength + packedEntryBytes(first) <= manifest.maxPageBytes) {
      throw new Error('Post-search v5 visibility pages are not canonically byte-packed');
    }
    for (const record of page.entries) {
      const key = record[0];
      if (previousKey !== null && compareText(previousKey, key) >= 0) {
        throw new Error('Post-search v5 visibility records are not globally unique and sorted');
      }
      previousKey = key;
      if (key === EMPTY_PAGE_KEY) {
        if (record[1] !== EMPTY_PAGE_VALUE) {
          throw new Error('Invalid post-search v5 empty visibility marker');
        }
        sawEmptyMarker = true;
      } else if (key.startsWith('a:')) {
        if (coordinates.length >= manifest.coordinateStateCount) {
          throw new Error('Post-search v5 coordinate records exceed their declared bounds');
        }
        const coordinateStr = key.slice(2);
        const coordBytes = utf8ByteLengthBounded(coordinateStr, manifest.bounds.maxCoordinateBytes);
        if (coordBytes < 0) {
          throw new Error('Post-search v5 coordinate records exceed their declared bounds');
        }
        const state = parseValidatedCoordinateRecord(coordinateStr, record[1]);
        if (state.winner !== null) addressWinnerCount += 1;
        if (state.deletion !== null) addressDeletionCount += 1;
        upperBoundJsonBytes += 250 + coordBytes * 6;
        coordinates.push(state);
      } else if (key.startsWith('e:')) {
        if (exactTombstones.length >= manifest.exactTombstoneCount) {
          throw new Error('Post-search v5 exact records exceed their declared count');
        }
        const tombstone = parseValidatedExactRecord(key, record[1]);
        upperBoundJsonBytes += 260;
        exactTombstones.push(tombstone);
      } else {
        throw new Error('Invalid post-search v5 visibility record key');
      }
    }
    previousPage = { byteLength: descriptor.byteLength, entryCount: descriptor.entryCount };
  }
  const recordCount = exactTombstones.length + coordinates.length;
  if (sawEmptyMarker !== (recordCount === 0)
    || (sawEmptyMarker && (manifest.pageCount !== 1 || manifest.pages[0]?.entryCount !== 1))) {
    throw new Error('Post-search v5 empty visibility marker is inconsistent');
  }

  const overlay: PostSearchV5VisibilityOverlay = Object.freeze({
    format: POST_SEARCH_V5_VISIBILITY_OVERLAY_FORMAT,
    bounds: manifest.bounds,
    exactTombstones: Object.freeze(exactTombstones),
    coordinates: Object.freeze(coordinates),
  });
  if (upperBoundJsonBytes > manifest.bounds.maxSerializedBytes) {
    if (encoder.encode(JSON.stringify(overlay)).byteLength > manifest.bounds.maxSerializedBytes) {
      throw new Error('Post-search v5 overlay exceeds maxSerializedBytes');
    }
  }

  const actualCounts = {
    exactTombstoneCount: exactTombstones.length,
    coordinateStateCount: coordinates.length,
    addressWinnerCount,
    addressDeletionCount,
  };
  assertManifestCounts(manifest, actualCounts);
  if (visitedBlocks.size !== manifest.reachableNodeCount) {
    throw new Error('Post-search v5 visibility overlay reachable-node count is inconsistent');
  }
  const result: PostSearchV5ReadVisibilityOverlay = {
    root,
    overlay,
    manifest,
    ...actualCounts,
    pageCount: manifest.pageCount,
    reachableNodeCount: manifest.reachableNodeCount,
  };
  assertExpectedCounts(result, expected);
  return result;
}

export function parsePostSearchV5OverlayStoreManifest(
  raw: string,
): PostSearchV5OverlayStoreManifest {
  let value: unknown;
  try {
    value = JSON.parse(raw);
  } catch {
    throw new Error('Invalid post-search v5 visibility overlay manifest JSON');
  }
  if (!isRecord(value)
    || value.format !== POST_SEARCH_V5_OVERLAY_STORE_FORMAT
    || value.overlayFormat !== POST_SEARCH_V5_VISIBILITY_OVERLAY_FORMAT
    || value.packedPageFormat !== POST_SEARCH_V5_PACKED_PAGE_FORMAT
    || !Array.isArray(value.pages)) {
    throw new Error('Unsupported post-search v5 visibility overlay manifest');
  }
  const bounds = parsePostSearchV5OverlayBounds(value.bounds);
  const maxPageBytes = pageByteLimit(value.maxPageBytes);
  const exactTombstoneCount = nonNegativeInteger(value.exactTombstoneCount, 'exactTombstoneCount');
  const coordinateStateCount = nonNegativeInteger(value.coordinateStateCount, 'coordinateStateCount');
  const addressWinnerCount = nonNegativeInteger(value.addressWinnerCount, 'addressWinnerCount');
  const addressDeletionCount = nonNegativeInteger(value.addressDeletionCount, 'addressDeletionCount');
  const pageCount = positiveInteger(value.pageCount, 'pageCount');
  const reachableNodeCount = positiveInteger(value.reachableNodeCount, 'reachableNodeCount');
  if (pageCount > POST_SEARCH_V5_OVERLAY_MAX_PAGES || value.pages.length !== pageCount) {
    throw new Error('Post-search v5 visibility overlay manifest page count is invalid');
  }
  if (exactTombstoneCount > bounds.maxExactTombstones
    || coordinateStateCount > bounds.maxCoordinates
    || addressWinnerCount > coordinateStateCount
    || addressDeletionCount > coordinateStateCount) {
    throw new Error('Post-search v5 visibility overlay manifest counts exceed their bounds');
  }
  const pages = value.pages.map((candidate, index) => parsePageDescriptor(candidate, index, maxPageBytes));
  const entryCount = pages.reduce((sum, page) => safeAdd(sum, page.entryCount), 0);
  const storedRecordCount = safeAdd(exactTombstoneCount, coordinateStateCount);
  if (entryCount !== storedRecordCount && !(storedRecordCount === 0 && entryCount === 1)) {
    throw new Error('Post-search v5 visibility overlay page record count is inconsistent');
  }
  const expectedReachable = pageCount + 1 + canonicalDirectoryNodeCount(pageCount + 1);
  if (reachableNodeCount !== expectedReachable) {
    throw new Error('Post-search v5 visibility overlay reachable-node count is invalid');
  }
  const manifest: PostSearchV5OverlayStoreManifest = {
    format: POST_SEARCH_V5_OVERLAY_STORE_FORMAT,
    overlayFormat: POST_SEARCH_V5_VISIBILITY_OVERLAY_FORMAT,
    packedPageFormat: POST_SEARCH_V5_PACKED_PAGE_FORMAT,
    bounds,
    maxPageBytes,
    exactTombstoneCount,
    coordinateStateCount,
    addressWinnerCount,
    addressDeletionCount,
    pageCount,
    reachableNodeCount,
    pages,
  };
  if (JSON.stringify(manifest) !== raw) {
    throw new Error('Post-search v5 visibility overlay manifest is not canonical');
  }
  return manifest;
}

async function readPublicDirectoryOnce(
  store: Store,
  root: CID,
  visitedBlocks: Set<string>,
): Promise<TreeEntry[]> {
  const rootBytes = await readPublicBlock(store, root, Number.MAX_SAFE_INTEGER, 'visibility overlay root');
  visitedBlocks.add(toHex(root.hash));
  const rootNode = tryDecodeTreeNode(rootBytes);
  if (!rootNode || (rootNode.type !== LinkType.Dir && rootNode.type !== LinkType.Fanout)) {
    throw new Error('Post-search v5 visibility overlay root is not a directory');
  }

  const entries: TreeEntry[] = [];
  const collectNode = async (node: NonNullable<ReturnType<typeof tryDecodeTreeNode>>): Promise<void> => {
    if (node.type === LinkType.Dir) {
      for (const link of node.links) {
        if (link.name !== undefined) {
          entries.push({
            name: link.name,
            cid: link.key ? { hash: link.hash, key: link.key } : { hash: link.hash },
            size: link.size,
            type: link.type,
            meta: link.meta,
          });
        }
      }
      return;
    }
    if (node.type === LinkType.Fanout) {
      const childNodes = await mapWithConcurrency(
        node.links,
        PAGE_READ_CONCURRENCY,
        async (link) => {
          const childCid: CID = link.key ? { hash: link.hash, key: link.key } : { hash: link.hash };
          const childBytes = await readPublicBlock(store, childCid, Number.MAX_SAFE_INTEGER, 'visibility overlay directory');
          visitedBlocks.add(toHex(childCid.hash));
          const childNode = tryDecodeTreeNode(childBytes);
          if (!childNode || (childNode.type !== LinkType.Dir && childNode.type !== LinkType.Fanout)) {
            throw new Error('Post-search v5 visibility overlay directory fanout child is invalid');
          }
          return childNode;
        },
      );
      for (const childNode of childNodes) {
        await collectNode(childNode);
      }
      return;
    }
    throw new Error('Post-search v5 visibility overlay root is not a directory');
  };

  await collectNode(rootNode);
  return entries;
}

function validateOverlayForWrite(overlay: PostSearchV5VisibilityOverlay): {
  bounds: PostSearchV5OverlayBounds;
  addressWinnerCount: number;
  addressDeletionCount: number;
} {
  if (overlay.format !== POST_SEARCH_V5_VISIBILITY_OVERLAY_FORMAT) {
    throw new Error('Unsupported post-search v5 overlay format');
  }
  const bounds = normalizePostSearchV5OverlayBounds(overlay.bounds);
  if (overlay.exactTombstones.length > bounds.maxExactTombstones
    || overlay.coordinates.length > bounds.maxCoordinates) {
    throw new Error('Post-search v5 overlay exceeds configured bounds');
  }
  let upperBoundJsonBytes = 400;
  let previousExact = '';
  for (const tombstone of overlay.exactTombstones) {
    if (!isRecord(tombstone)
      || !isCanonicalHex(tombstone.pubkey)
      || !isCanonicalHex(tombstone.targetEventId)
      || !isCanonicalHex(tombstone.eventId)
      || !isTimestamp(tombstone.createdAt)) {
      throw new Error('Invalid post-search v5 exact tombstone');
    }
    const key = `${tombstone.pubkey}:${tombstone.targetEventId}`;
    if (key <= previousExact) {
      throw new Error('Post-search v5 exact tombstones are not unique and sorted');
    }
    previousExact = key;
    upperBoundJsonBytes += 260;
  }

  let addressWinnerCount = 0;
  let addressDeletionCount = 0;
  let previousCoordinate = '';
  for (const state of overlay.coordinates) {
    if (!isRecord(state) || typeof state.coordinate !== 'string' || !isCanonicalCoordinate(state.coordinate)) {
      throw new Error('Invalid post-search v5 coordinate');
    }
    const coordBytes = utf8ByteLengthBounded(state.coordinate, bounds.maxCoordinateBytes);
    if (coordBytes < 0) {
      throw new Error('Post-search v5 coordinate exceeds maxCoordinateBytes');
    }
    if (state.winner !== null && !isValidReference(state.winner)) {
      throw new Error('Invalid post-search v5 event reference');
    }
    if (state.deletion !== null && !isValidReference(state.deletion)) {
      throw new Error('Invalid post-search v5 event reference');
    }
    if (state.coordinate <= previousCoordinate || (!state.winner && !state.deletion)) {
      throw new Error('Post-search v5 coordinates are not canonical and sorted');
    }
    if (state.winner && state.deletion && state.winner.createdAt <= state.deletion.createdAt) {
      throw new Error('Post-search v5 coordinate state is not compact');
    }
    if (state.winner) addressWinnerCount += 1;
    if (state.deletion) addressDeletionCount += 1;
    previousCoordinate = state.coordinate;
    upperBoundJsonBytes += 250 + coordBytes * 6;
  }

  if (upperBoundJsonBytes > bounds.maxSerializedBytes) {
    serializePostSearchV5VisibilityOverlay(overlay);
  }
  return { bounds, addressWinnerCount, addressDeletionCount };
}

function exactRecord(tombstone: PostSearchV5ExactTombstone): VisibilityRecord {
  return [
    `e:${tombstone.pubkey}:${tombstone.targetEventId}`,
    `["${tombstone.eventId}",${tombstone.createdAt}]`,
  ];
}

function coordinateRecord(state: PostSearchV5CoordinateState): VisibilityRecord {
  const winner = state.winner ? `["${state.winner.eventId}",${state.winner.createdAt}]` : 'null';
  const deletion = state.deletion ? `["${state.deletion.eventId}",${state.deletion.createdAt}]` : 'null';
  return [`a:${state.coordinate}`, `[${winner},${deletion}]`];
}

function parseValidatedExactRecord(key: string, rawValue: string): PostSearchV5ExactTombstone {
  if (key.length !== 2 + 64 + 1 + 64 || key.charCodeAt(66) !== 58 /* ':' */) {
    throw new Error('Invalid post-search v5 exact visibility record key');
  }
  const pubkey = key.slice(2, 66);
  const targetEventId = key.slice(67);
  if (!HEX_64.test(pubkey) || !HEX_64.test(targetEventId)) {
    throw new Error('Invalid post-search v5 exact tombstone');
  }
  let value: unknown;
  try {
    value = JSON.parse(rawValue);
  } catch {
    throw new Error('Invalid post-search v5 exact visibility record JSON');
  }
  const reference = parseReferenceTuple(value, 'exact visibility record');
  if (!HEX_64.test(reference.eventId)) {
    throw new Error('Invalid post-search v5 exact tombstone');
  }
  if (`["${reference.eventId}",${reference.createdAt}]` !== rawValue) {
    throw new Error('Post-search v5 exact visibility record is not canonical JSON');
  }
  return Object.freeze({
    pubkey,
    targetEventId,
    eventId: reference.eventId,
    createdAt: reference.createdAt,
  });
}

function parseValidatedCoordinateRecord(coordinate: string, rawValue: string): PostSearchV5CoordinateState {
  if (!isCanonicalCoordinate(coordinate)) {
    throw new Error('Invalid post-search v5 coordinate');
  }
  let value: unknown;
  try {
    value = JSON.parse(rawValue);
  } catch {
    throw new Error('Invalid post-search v5 coordinate visibility record JSON');
  }
  if (!Array.isArray(value) || value.length !== 2) {
    throw new Error('Invalid post-search v5 coordinate visibility record');
  }
  const winner = value[0] === null ? null : parseReferenceTuple(value[0], 'coordinate winner');
  const deletion = value[1] === null ? null : parseReferenceTuple(value[1], 'coordinate deletion');
  if (winner && !HEX_64.test(winner.eventId)) {
    throw new Error('Invalid post-search v5 event reference');
  }
  if (deletion && !HEX_64.test(deletion.eventId)) {
    throw new Error('Invalid post-search v5 event reference');
  }
  const canonical = `[${winner ? `["${winner.eventId}",${winner.createdAt}]` : 'null'},${deletion ? `["${deletion.eventId}",${deletion.createdAt}]` : 'null'}]`;
  if (canonical !== rawValue) {
    throw new Error('Post-search v5 coordinate visibility record is not canonical JSON');
  }
  if (!winner && !deletion) {
    throw new Error('Post-search v5 coordinates are not canonical and sorted');
  }
  if (winner && deletion && winner.createdAt <= deletion.createdAt) {
    throw new Error('Post-search v5 coordinate state is not compact');
  }
  return Object.freeze({
    coordinate,
    winner,
    deletion,
  });
}

function parseReferenceTuple(value: unknown, label: string): PostSearchV5EventReference {
  if (!Array.isArray(value) || value.length !== 2
    || typeof value[0] !== 'string'
    || !Number.isSafeInteger(value[1]) || (value[1] as number) < 0) {
    throw new Error(`Invalid post-search v5 ${label}`);
  }
  return Object.freeze({ eventId: value[0], createdAt: value[1] as number });
}

function isCanonicalCoordinate(value: string): boolean {
  const first = value.indexOf(':');
  const second = value.indexOf(':', first + 1);
  if (first <= 0 || second < 0) {
    return false;
  }
  const kindStr = value.slice(0, first);
  const kind = Number(kindStr);
  if (kind !== ADDRESSABLE_POST_KIND || String(kind) !== kindStr) {
    return false;
  }
  const pubkey = value.slice(first + 1, second);
  return HEX_64.test(pubkey);
}

function utf8ByteLengthBounded(value: string, maxBytes: number): number {
  if (value.length > maxBytes) {
    return -1;
  }
  // Fast path: check if purely ASCII (code unit <= 0x7f).
  let ascii = true;
  for (let i = 0; i < value.length; i += 1) {
    if (value.charCodeAt(i) > 0x7f) {
      ascii = false;
      break;
    }
  }
  if (ascii) {
    return value.length;
  }
  const byteLength = encoder.encode(value).byteLength;
  return byteLength <= maxBytes ? byteLength : -1;
}

function assertManifestCounts(
  manifest: PostSearchV5OverlayStoreManifest,
  actual: {
    exactTombstoneCount: number;
    coordinateStateCount: number;
    addressWinnerCount: number;
    addressDeletionCount: number;
  },
): void {
  for (const key of [
    'exactTombstoneCount',
    'coordinateStateCount',
    'addressWinnerCount',
    'addressDeletionCount',
  ] as const) {
    if (manifest[key] !== actual[key]) {
      throw new Error(`Post-search v5 visibility overlay ${key} is inconsistent`);
    }
  }
}

function assertExpectedCounts(
  actual: PostSearchV5ReadVisibilityOverlay,
  expected: PostSearchV5OverlayStoreExpected,
): void {
  for (const key of [
    'exactTombstoneCount',
    'coordinateStateCount',
    'addressWinnerCount',
    'addressDeletionCount',
    'pageCount',
    'reachableNodeCount',
  ] as const) {
    if (expected[key] !== undefined && expected[key] !== actual[key]) {
      throw new Error(`Post-search v5 visibility overlay does not match expected ${key}`);
    }
  }
}

function parsePageDescriptor(
  value: unknown,
  index: number,
  maxPageBytes: number,
): PostSearchV5OverlayPageDescriptor {
  if (!isRecord(value)) {
    throw new Error(`Invalid post-search v5 visibility page descriptor at ${index}`);
  }
  const root = canonicalPublicNhash(value.root, `visibility page ${index}`);
  const entryCount = positiveInteger(value.entryCount, `page ${index} entryCount`);
  const byteLength = positiveInteger(value.byteLength, `page ${index} byteLength`);
  if (entryCount > POST_SEARCH_V5_PACKED_PAGE_MAX_ENTRIES || byteLength > maxPageBytes) {
    throw new Error(`Post-search v5 visibility page descriptor exceeds its bounds at ${index}`);
  }
  return { root: nhashEncode(root), entryCount, byteLength };
}

function packedEntryBytes(entry: VisibilityRecord): number {
  return postSearchV5PackedPageEntryByteLength(entry[0], entry[1]);
}

function pageByteLimit(value: unknown): number {
  const normalized = value === undefined ? POST_SEARCH_V5_PACKED_PAGE_MAX_BYTES : value;
  if (!Number.isSafeInteger(normalized)
    || (normalized as number) < MIN_PACKED_PAGE_BYTES
    || (normalized as number) > POST_SEARCH_V5_PACKED_PAGE_MAX_BYTES) {
    throw new Error('Invalid post-search v5 visibility overlay page byte limit');
  }
  return normalized as number;
}

function pageEntryName(index: number): string {
  return `${PAGE_ENTRY_PREFIX}${index.toString().padStart(8, '0')}`;
}

function canonicalDirectoryNodeCount(entryCount: number): number {
  if (entryCount <= DEFAULT_MAX_LINKS) {
    return 1;
  }
  let nodes = 0;
  let spans = entryCount;
  while (spans > DEFAULT_MAX_LINKS) {
    spans = Math.ceil(spans / DEFAULT_MAX_LINKS);
    nodes += spans;
  }
  return nodes + 1;
}

async function writePublicBlock(store: Store, bytes: Uint8Array): Promise<CID> {
  const hash = await sha256(bytes);
  await store.put(hash, bytes);
  return { hash };
}

async function readPublicBlock(
  store: Store,
  root: CID,
  maxBytes: number,
  label: string,
): Promise<Uint8Array> {
  assertPublicCid(root, label);
  const bytes = await store.get(root.hash);
  if (!bytes) {
    throw new Error(`Missing post-search v5 ${label} block`);
  }
  if (bytes.length > maxBytes) {
    throw new Error(`Post-search v5 ${label} exceeds its byte bound`);
  }
  if (!hashEquals(await sha256(bytes), root.hash)) {
    throw new Error(`Post-search v5 ${label} block hash mismatch`);
  }
  return bytes;
}

async function mapWithConcurrency<T, U>(
  items: readonly T[],
  concurrency: number,
  mapper: (item: T, index: number) => Promise<U>,
): Promise<U[]> {
  if (items.length === 0) {
    return [];
  }
  if (items.length === 1) {
    return [await mapper(items[0]!, 0)];
  }
  const results = new Array<U>(items.length);
  let nextIndex = 0;
  const workerCount = Math.min(concurrency, items.length);
  await Promise.all(Array.from({ length: workerCount }, async () => {
    while (nextIndex < items.length) {
      const index = nextIndex;
      nextIndex += 1;
      results[index] = await mapper(items[index]!, index);
    }
  }));
  return results;
}

function canonicalPublicNhash(value: unknown, label: string): CID {
  if (typeof value !== 'string') {
    throw new Error(`Invalid post-search v5 ${label} root`);
  }
  let root: CID;
  try {
    root = nhashDecode(value);
  } catch {
    throw new Error(`Invalid post-search v5 ${label} root`);
  }
  assertPublicCid(root, label);
  if (nhashEncode(root) !== value) {
    throw new Error(`Noncanonical post-search v5 ${label} root`);
  }
  return root;
}

function assertPublicCid(root: CID, label: string): void {
  if (!(root?.hash instanceof Uint8Array) || root.hash.length !== 32 || root.key !== undefined) {
    throw new Error(`Invalid public post-search v5 ${label} CID`);
  }
}

function assertUniqueRootEntries(entries: readonly TreeEntry[]): void {
  const names = new Set<string>();
  for (const entry of entries) {
    if (names.has(entry.name)) {
      throw new Error(`Duplicate post-search v5 visibility overlay root link: ${entry.name}`);
    }
    names.add(entry.name);
  }
}

function decodeUtf8(bytes: Uint8Array, label: string): string {
  try {
    const value = decoder.decode(bytes);
    if (!equalBytes(encoder.encode(value), bytes)) {
      throw new Error('noncanonical');
    }
    return value;
  } catch {
    throw new Error(`Invalid UTF-8 in post-search v5 ${label}`);
  }
}

function positiveInteger(value: unknown, name: string): number {
  if (!Number.isSafeInteger(value) || (value as number) <= 0) {
    throw new Error(`Invalid post-search v5 visibility overlay ${name}`);
  }
  return value as number;
}

function nonNegativeInteger(value: unknown, name: string): number {
  if (!Number.isSafeInteger(value) || (value as number) < 0) {
    throw new Error(`Invalid post-search v5 visibility overlay ${name}`);
  }
  return value as number;
}

function safeAdd(left: number, right: number): number {
  const sum = left + right;
  if (!Number.isSafeInteger(sum)) {
    throw new Error('Post-search v5 visibility overlay count overflow');
  }
  return sum;
}

function compareText(left: string, right: string): number { return left < right ? -1 : left > right ? 1 : 0; }

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value);
}

function isCanonicalHex(value: unknown): value is string {
  return typeof value === 'string' && HEX_64.test(value);
}

function isTimestamp(value: unknown): value is number {
  return typeof value === 'number' && Number.isSafeInteger(value) && value >= 0;
}

function isValidReference(value: unknown): value is PostSearchV5EventReference {
  return isRecord(value) && isCanonicalHex(value.eventId) && isTimestamp(value.createdAt);
}

function equalBytes(left: Uint8Array, right: Uint8Array): boolean {
  if (left.length !== right.length) {
    return false;
  }
  let difference = 0;
  for (let index = 0; index < left.length; index += 1) {
    difference |= left[index]! ^ right[index]!;
  }
  return difference === 0;
}
