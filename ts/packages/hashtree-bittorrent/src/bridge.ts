/**
 * Trustless BitTorrent <-> Hashtree / FIPS bridge (TypeScript counterpart to Rust `hashtree-bittorrent::bridge`):
 *
 * - **v2 & hybrid torrents (`btmh`)**: Zero-mapper deterministic SHA-256 raw-blob tree.
 *   - Raw bencoded `info` dict stored at `infoHashV2 = SHA256(infoBytes)`.
 *   - Every non-empty file's BEP 52 Merkle tree stored directly as raw blobs:
 *     16 KiB raw leaf blocks at `SHA256(block)` + 64-byte internal `left || right` nodes
 *     at `SHA256(left || right)`, rooted at `piecesRoot`.
 *   - Supports partial piece/file sharing from piece 0 using authenticated uncle paths.
 * - **v1-only torrents (`btih`)**: WoT-ranked, session-blacklisted NIP-35 hints (`btinfo` +
 *   full `htree:<nhash>` or partial `htree-file` with optional `edge_blob`), strictly verified
 *   via `SHA1(rawInfo) === btih` (auto-upgrading to v2 if hybrid!) and per-piece SHA-1 checks.
 *
 * Lazy-loaded with `p2p-runtime.ts` / `exit-torrent` so initial bundle stays minimal.
 */
import { sha256 } from '@noble/hashes/sha2.js'
import { parseInfoDict, type ExitTorrentMetadata } from './bt-engine.js'
import {
  FileMerkleVerifier,
  MERKLE_BLOCK_SIZE,
  ZERO_HASH,
  computeMerkleRootRecording,
  hashesEqual32,
  log2Pow2,
  merklePadHash,
  nextPow2,
} from './merkle.js'

export const MAX_BRIDGE_INFO_BYTES = 16 * 1024 * 1024
export const MAX_BRIDGE_READ_BYTES = 16 * 1024 * 1024
export const MAX_V1_EDGE_BLOB_BYTES = 2 * MAX_BRIDGE_READ_BYTES + 4
export const DEFAULT_MAX_HINT_CANDIDATES = 3
const V2_FETCH_CONCURRENCY = 16

/** Thrown whenever a fetched blob or mirror piece fails cryptographic verification (caller should blacklist immediately). */
export class BridgeTamperError extends Error {
  constructor(message: string) {
    super(message)
    this.name = 'BridgeTamperError'
  }
}

export interface RawBlobStore {
  get(hash: Uint8Array): Promise<Uint8Array | null>
  put(hash: Uint8Array, data: Uint8Array): Promise<boolean>
}

function hexToBytes(hex: string): Uint8Array {
  const clean = hex.trim().toLowerCase()
  if (clean.length % 2 !== 0 || !/^[0-9a-f]+$/.test(clean)) {
    throw new Error('Invalid hex hash')
  }
  const out = new Uint8Array(clean.length / 2)
  for (let i = 0; i < out.length; i++) {
    out[i] = parseInt(clean.slice(i * 2, i * 2 + 2), 16)
  }
  return out
}

function bytesToHex(bytes: Uint8Array): string {
  let out = ''
  for (let i = 0; i < bytes.length; i++) out += bytes[i].toString(16).padStart(2, '0')
  return out
}

async function sha1(bytes: Uint8Array): Promise<Uint8Array> {
  const buf = new Uint8Array(bytes.byteLength)
  buf.set(bytes)
  return new Uint8Array(await crypto.subtle.digest('SHA-1', buf))
}

function bytesEqualAt(a: Uint8Array, b: Uint8Array, bOffset = 0): boolean {
  if (bOffset + a.length > b.length) return false
  let diff = 0
  for (let i = 0; i < a.length; i++) diff |= a[i] ^ b[bOffset + i]
  return diff === 0
}

function verifyRawSha256(expected: Uint8Array, data: Uint8Array, label: string): void {
  if (!hashesEqual32(sha256(data), expected)) {
    throw new BridgeTamperError(`${label} failed SHA-256 verification`)
  }
}

// ---------------------------------------------------------------------------
// BEP 52 v2 / Hybrid deterministic raw-blob Hashtree bridge
// ---------------------------------------------------------------------------

export async function storeV2Info(
  store: RawBlobStore,
  rawInfoBytes: Uint8Array,
  expectedInfoHashV2?: string,
): Promise<string> {
  if (!rawInfoBytes.byteLength || rawInfoBytes.byteLength > MAX_BRIDGE_INFO_BYTES) {
    throw new Error('Invalid raw info dict size')
  }
  const digest = sha256(rawInfoBytes)
  const hex = bytesToHex(digest)
  if (expectedInfoHashV2 && expectedInfoHashV2.trim().toLowerCase() !== hex) {
    throw new BridgeTamperError('raw info dict SHA-256 does not match expected infoHashV2')
  }
  await store.put(digest, rawInfoBytes)
  return hex
}

export async function fetchVerifiedV2Info(
  store: RawBlobStore,
  infoHashV2Hex: string,
): Promise<{ meta: ExitTorrentMetadata; rawInfoBytes: Uint8Array } | null> {
  const clean = infoHashV2Hex.trim().toLowerCase()
  if (!/^[0-9a-f]{64}$/.test(clean)) return null
  const expected = hexToBytes(clean)
  const raw = await store.get(expected)
  if (!raw) return null
  if (!raw.byteLength || raw.byteLength > MAX_BRIDGE_INFO_BYTES) {
    throw new BridgeTamperError('v2 info dict exceeds 16 MiB limit')
  }
  verifyRawSha256(expected, raw, 'v2 info dict')
  const meta = parseInfoDict(raw)
  if (meta.version !== 'v2' && meta.version !== 'hybrid') {
    throw new BridgeTamperError('raw info dict at infoHashV2 is not v2 or hybrid')
  }
  meta.infoHashV2 = clean
  return { meta, rawInfoBytes: raw }
}

/**
 * Build and store all non-padding 64-byte BEP 52 internal Merkle nodes (`left || right`)
 * above `blockHashes`, returning `piecesRoot`. Verifies `expectedPiecesRoot` BEFORE writing.
 */
export async function storeV2MerkleNodes(
  store: RawBlobStore,
  blockHashes: readonly Uint8Array[],
  expectedPiecesRoot?: Uint8Array,
): Promise<Uint8Array> {
  if (!blockHashes.length) throw new Error('Empty file has no BEP 52 piecesRoot')
  const nodes = new Map<string, Uint8Array>()
  const root = computeMerkleRootRecording(blockHashes, nextPow2(blockHashes.length), ZERO_HASH, nodes)
  if (expectedPiecesRoot && !hashesEqual32(root, expectedPiecesRoot)) {
    throw new BridgeTamperError('Computed BEP 52 piecesRoot does not match expected root')
  }
  for (const [parentHex, nodeBytes] of nodes) {
    await store.put(hexToBytes(parentHex), nodeBytes)
  }
  return root
}

/**
 * Store a complete non-empty file as deterministic BEP 52 raw Hashtree blobs:
 * 16 KiB raw leaf blocks at `SHA256(block)` + 64-byte internal Merkle nodes up to `piecesRoot`.
 */
export async function storeV2FileBlobs(
  store: RawBlobStore,
  fileData: Uint8Array,
  expectedPiecesRoot?: Uint8Array,
): Promise<Uint8Array> {
  if (!fileData.byteLength) throw new Error('Empty file has no BEP 52 piecesRoot')
  const blockHashes: Uint8Array[] = []
  for (let off = 0; off < fileData.byteLength; off += MERKLE_BLOCK_SIZE) {
    const end = Math.min(fileData.byteLength, off + MERKLE_BLOCK_SIZE)
    blockHashes.push(sha256(fileData.subarray(off, end)))
  }
  const root = await storeV2MerkleNodes(store, blockHashes, expectedPiecesRoot)
  let idx = 0
  for (let off = 0; off < fileData.byteLength; off += MERKLE_BLOCK_SIZE) {
    const end = Math.min(fileData.byteLength, off + MERKLE_BLOCK_SIZE)
    await store.put(blockHashes[idx++], fileData.slice(off, end))
  }
  return root
}

/**
 * Store a single verified BEP 52 piece (its 16 KiB raw leaf blocks, its internal subtree nodes,
 * and all authenticated ancestor nodes cached on `verifier` up to `piecesRoot`) so partial
 * downloaders immediately share verified pieces over FIPS from piece 0.
 */
export async function storeV2PieceBlobs(
  store: RawBlobStore,
  verifier: FileMerkleVerifier,
  relPiece: number,
  pieceData: Uint8Array,
): Promise<Uint8Array> {
  if (!pieceData.byteLength || pieceData.byteLength > verifier.pieceLength) {
    throw new Error('Invalid v2 piece byte length')
  }
  const blockHashes: Uint8Array[] = []
  for (let off = 0; off < pieceData.byteLength; off += MERKLE_BLOCK_SIZE) {
    const end = Math.min(pieceData.byteLength, off + MERKLE_BLOCK_SIZE)
    blockHashes.push(sha256(pieceData.subarray(off, end)))
  }
  const leafCount = verifier.needsPieceLayer ? verifier.blocksPerPiece : nextPow2(blockHashes.length)
  const subtreeNodes = new Map<string, Uint8Array>()
  const pieceHash = computeMerkleRootRecording(blockHashes, leafCount, ZERO_HASH, subtreeNodes)
  const expected = verifier.getPieceHash(relPiece)
  if (expected && !hashesEqual32(pieceHash, expected)) {
    throw new BridgeTamperError('BEP 52 piece hash mismatch')
  }

  let idx = 0
  for (let off = 0; off < pieceData.byteLength; off += MERKLE_BLOCK_SIZE) {
    const end = Math.min(pieceData.byteLength, off + MERKLE_BLOCK_SIZE)
    await store.put(blockHashes[idx++], pieceData.slice(off, end))
  }
  for (const [parentHex, nodeBytes] of subtreeNodes) {
    await store.put(hexToBytes(parentHex), nodeBytes)
  }
  for (const [parentHex, nodeBytes] of verifier.getVerifiedInternalNodes()) {
    await store.put(hexToBytes(parentHex), nodeBytes)
  }
  return pieceHash
}

/**
 * Read an authenticated byte range `[start, endInclusive]` from a BEP 52 v2/hybrid file's
 * deterministic raw-blob Merkle tree stored in `store`.
 *
 * Returns `null` on a clean cache/peer miss; throws `BridgeTamperError` on any SHA-256 or length mismatch.
 */
export async function readV2FileRange(
  store: RawBlobStore,
  piecesRoot: Uint8Array,
  fileLength: number,
  start: number,
  endInclusive: number,
): Promise<Uint8Array | null> {
  if (fileLength <= 0) throw new Error('Empty file has no readable range')
  if (start < 0 || endInclusive < start || endInclusive >= fileLength) {
    throw new Error('v2 read range out of bounds')
  }
  const outLen = endInclusive - start + 1
  if (outLen > MAX_BRIDGE_READ_BYTES) {
    throw new Error('v2 read range exceeds 16 MiB limit')
  }

  const numBlocks = Math.ceil(fileLength / MERKLE_BLOCK_SIZE)
  const treeLeaves = nextPow2(numBlocks)
  const numLayers = log2Pow2(treeLeaves)

  if (numLayers === 0) {
    const blob = await store.get(piecesRoot)
    if (!blob) return null
    if (blob.byteLength !== fileLength) {
      throw new BridgeTamperError('v2 single-block leaf length mismatch')
    }
    verifyRawSha256(piecesRoot, blob, 'v2 single-block leaf')
    return blob.slice(start, endInclusive + 1)
  }

  const firstBlock = Math.floor(start / MERKLE_BLOCK_SIZE)
  const lastBlock = Math.floor(endInclusive / MERKLE_BLOCK_SIZE)

  let frontier: Array<{ nodeIndex: number; hash: Uint8Array }> = [{ nodeIndex: 0, hash: piecesRoot }]
  for (let layer = numLayers; layer >= 1; layer--) {
    const childSpan = 1 << (layer - 1)
    const childPad = merklePadHash(layer - 1)
    const nextFrontier: Array<{ nodeIndex: number; hash: Uint8Array }> = []

    for (let i = 0; i < frontier.length; i += V2_FETCH_CONCURRENCY) {
      const batch = frontier.slice(i, i + V2_FETCH_CONCURRENCY)
      const fetched = await Promise.all(batch.map((item) => store.get(item.hash)))
      for (let j = 0; j < batch.length; j++) {
        const bytes = fetched[j]
        if (!bytes) return null
        if (bytes.byteLength !== 64) {
          throw new BridgeTamperError('v2 internal Merkle node must be 64 bytes')
        }
        verifyRawSha256(batch[j].hash, bytes, 'v2 Merkle node')
        const left = bytes.subarray(0, 32)
        const right = bytes.subarray(32, 64)
        const children = [
          { idx: batch[j].nodeIndex * 2, h: left },
          { idx: batch[j].nodeIndex * 2 + 1, h: right },
        ]
        for (const child of children) {
          const cStart = child.idx * childSpan
          const cEnd = cStart + childSpan - 1
          if (cEnd < firstBlock || cStart > lastBlock) continue
          if (cStart < numBlocks && hashesEqual32(child.h, childPad)) {
            throw new BridgeTamperError('unexpected BEP 52 padding hash inside live file range')
          }
          nextFrontier.push({ nodeIndex: child.idx, hash: new Uint8Array(child.h) })
        }
      }
    }
    frontier = nextFrontier
  }

  if (frontier.length !== lastBlock - firstBlock + 1) {
    throw new BridgeTamperError('v2 Merkle walk returned incomplete block frontier')
  }

  const out = new Uint8Array(outLen)
  let writeOff = 0
  for (let i = 0; i < frontier.length; i += V2_FETCH_CONCURRENCY) {
    const batch = frontier.slice(i, i + V2_FETCH_CONCURRENCY)
    const fetched = await Promise.all(batch.map((item) => store.get(item.hash)))
    for (let j = 0; j < batch.length; j++) {
      const bytes = fetched[j]
      if (!bytes) return null
      const blockIndex = batch[j].nodeIndex
      const blockStart = blockIndex * MERKLE_BLOCK_SIZE
      const expectedLen = Math.min(MERKLE_BLOCK_SIZE, fileLength - blockStart)
      if (bytes.byteLength !== expectedLen) {
        throw new BridgeTamperError('v2 leaf block length mismatch')
      }
      verifyRawSha256(batch[j].hash, bytes, 'v2 leaf block')
      const sliceStart = Math.max(0, start - blockStart)
      const sliceEnd = Math.min(bytes.byteLength, endInclusive + 1 - blockStart)
      const sub = bytes.subarray(sliceStart, sliceEnd)
      out.set(sub, writeOff)
      writeOff += sub.byteLength
    }
  }
  if (writeOff !== outLen) {
    throw new BridgeTamperError('v2 range assembly length mismatch')
  }
  return out
}

export async function* streamV2File(
  store: RawBlobStore,
  piecesRoot: Uint8Array,
  fileLength: number,
  chunkBytes = 1024 * 1024,
): AsyncGenerator<Uint8Array> {
  if (fileLength <= 0) return
  let offset = 0
  while (offset < fileLength) {
    const endInclusive = Math.min(fileLength - 1, offset + chunkBytes - 1)
    const chunk = await readV2FileRange(store, piecesRoot, fileLength, offset, endInclusive)
    if (!chunk) {
      throw new Error('BEP 52 v2 block unavailable from peers')
    }
    yield chunk
    offset = endInclusive + 1
  }
}

// ---------------------------------------------------------------------------
// v1-only (`btih`) trustless bridge + boundary `edge_blob` + anti-spam
// ---------------------------------------------------------------------------

/** Encode canonical `edge_blob`: `u32be(prefix.length) || prefix || suffix` (matches Rust bit-for-bit). */
export function encodeV1EdgeBlob(prefix: Uint8Array, suffix: Uint8Array): Uint8Array {
  const total = 4 + prefix.byteLength + suffix.byteLength
  if (total > MAX_V1_EDGE_BLOB_BYTES) throw new Error('edge_blob exceeds maximum size')
  const out = new Uint8Array(total)
  const view = new DataView(out.buffer, out.byteOffset, out.byteLength)
  view.setUint32(0, prefix.byteLength, false)
  out.set(prefix, 4)
  out.set(suffix, 4 + prefix.byteLength)
  return out
}

export function decodeV1EdgeBlob(bytes: Uint8Array): { prefix: Uint8Array; suffix: Uint8Array } {
  if (bytes.byteLength < 4 || bytes.byteLength > MAX_V1_EDGE_BLOB_BYTES) {
    throw new BridgeTamperError('invalid v1 edge_blob length')
  }
  const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength)
  const prefixLen = view.getUint32(0, false)
  if (4 + prefixLen > bytes.byteLength) {
    throw new BridgeTamperError('truncated v1 edge_blob')
  }
  return {
    prefix: bytes.subarray(4, 4 + prefixLen),
    suffix: bytes.subarray(4 + prefixLen),
  }
}

export async function storeV1Info(store: RawBlobStore, rawInfoBytes: Uint8Array): Promise<string> {
  if (!rawInfoBytes.byteLength || rawInfoBytes.byteLength > MAX_BRIDGE_INFO_BYTES) {
    throw new Error('Invalid raw info dict length')
  }
  const h = sha256(rawInfoBytes)
  await store.put(h, rawInfoBytes)
  return bytesToHex(h)
}

/**
 * Cryptographically verify raw bencoded `info` dict bytes against `expectedBtihHex` (SHA-1)
 * and optionally a trusted `infoHashV2` or expected `btinfo` SHA-256.
 *
 * Used for BOTH decrypted CHK-encrypted `btinfo:<nhash1...>` Hashtree files and raw
 * `btinfo:<sha256>` blobs so untrusted Nostr/peer pointers can never spoof torrent metadata.
 */
export async function verifyV1InfoBytes(
  raw: Uint8Array,
  expectedBtihHex: string,
  options: { expectedSha256Hex?: string; trustedInfoHashV2Hex?: string } = {},
): Promise<{ meta: ExitTorrentMetadata; rawInfoBytes: Uint8Array; btinfoHash: string }> {
  const cleanV1 = expectedBtihHex.trim().toLowerCase()
  if (!/^[0-9a-f]{40}$/.test(cleanV1)) {
    throw new BridgeTamperError('invalid expected btih infoHash')
  }
  if (!raw.byteLength || raw.byteLength > MAX_BRIDGE_INFO_BYTES) {
    throw new BridgeTamperError('btinfo dict exceeds 16 MiB limit')
  }
  const actualSha256Bytes = sha256(raw)
  const btinfoHash = bytesToHex(actualSha256Bytes)

  if (options.expectedSha256Hex) {
    const cleanExpected = options.expectedSha256Hex.trim().toLowerCase()
    if (!/^[0-9a-f]{64}$/.test(cleanExpected) || btinfoHash !== cleanExpected) {
      throw new BridgeTamperError('btinfo dict failed SHA-256 verification')
    }
  }

  let trustedV2Matched = false
  if (options.trustedInfoHashV2Hex) {
    const cleanV2 = options.trustedInfoHashV2Hex.trim().toLowerCase()
    if (!/^[0-9a-f]{64}$/.test(cleanV2) || btinfoHash !== cleanV2) {
      throw new BridgeTamperError('btinfo dict SHA-256 does not match infoHashV2')
    }
    trustedV2Matched = true
  }

  const sha1Digest = await sha1(raw)
  const sha1Matched = bytesEqualAt(sha1Digest, hexToBytes(cleanV1))
  if (!sha1Matched && !(trustedV2Matched && btinfoHash.startsWith(cleanV1))) {
    throw new BridgeTamperError('btinfo SHA-1 does not match btih infoHash')
  }
  const meta = parseInfoDict(raw)

  if (meta.version === 'v2') {
    if (!trustedV2Matched || !btinfoHash.startsWith(cleanV1)) {
      throw new BridgeTamperError('v2 info dict requires trusted infoHashV2 match')
    }
    meta.infoHashV2 = btinfoHash
  } else {
    if (!sha1Matched) {
      throw new BridgeTamperError('btinfo SHA-1 does not match btih infoHash')
    }
    if (meta.version === 'hybrid') {
      meta.infoHashV2 = btinfoHash
    }
  }

  return { meta, rawInfoBytes: raw, btinfoHash }
}

/**
 * Fetch and strictly verify a v1 `btinfo` blob against BOTH `SHA256 === btinfoHash` and
 * `SHA1 === expectedBtih`. If the parsed `info` dict turns out to be hybrid (`meta version: 2`
 * + `file tree`), `meta.version === 'hybrid'` and `meta.infoHashV2` is set so callers upgrade to v2!
 */
export async function fetchVerifiedV1Info(
  store: RawBlobStore,
  expectedBtihHex: string,
  btinfoSha256Hex: string,
  trustedInfoHashV2Hex?: string,
): Promise<{ meta: ExitTorrentMetadata; rawInfoBytes: Uint8Array } | null> {
  const cleanV1 = expectedBtihHex.trim().toLowerCase()
  const cleanInfo = btinfoSha256Hex.trim().toLowerCase()
  if (!/^[0-9a-f]{40}$/.test(cleanV1) || !/^[0-9a-f]{64}$/.test(cleanInfo)) return null

  const expectedInfoBytes = hexToBytes(cleanInfo)
  const raw = await store.get(expectedInfoBytes)
  if (!raw) return null
  const verified = await verifyV1InfoBytes(raw, cleanV1, {
    expectedSha256Hex: cleanInfo,
    trustedInfoHashV2Hex,
  })
  return { meta: verified.meta, rawInfoBytes: verified.rawInfoBytes }
}

export type V1MirrorSource =
  | {
      kind: 'full'
      readFileRange: (relPath: string, start: number, endExcl: number) => Promise<Uint8Array | null>
    }
  | {
      kind: 'single'
      readFileRange: (start: number, endExcl: number) => Promise<Uint8Array | null>
      edgeBlobHash?: string
    }

async function assembleAndVerifyV1Piece(
  blobStore: RawBlobStore,
  meta: ExitTorrentMetadata,
  fileIndex: number,
  source: V1MirrorSource,
  pieceIndex: number,
  edgeCache: { loaded?: { prefix: Uint8Array; suffix: Uint8Array } },
): Promise<Uint8Array | null> {
  if (!meta.pieceHashes || pieceIndex < 0 || pieceIndex >= meta.numPieces) {
    throw new Error('Metadata missing v1 piece hashes')
  }
  const pieceStart = pieceIndex * meta.pieceLength
  const pieceLen = Math.min(meta.pieceLength, meta.totalLength - pieceStart)
  if (pieceLen <= 0) throw new Error('Invalid v1 piece index')
  const pieceEnd = pieceStart + pieceLen
  const pieceBuf = new Uint8Array(pieceLen)

  if (source.kind === 'full') {
    for (const span of meta.rawSpanFiles) {
      const spanEnd = span.offset + span.length
      if (spanEnd <= pieceStart || span.offset >= pieceEnd) continue
      const ovStart = Math.max(pieceStart, span.offset)
      const ovEnd = Math.min(pieceEnd, spanEnd)
      const dstStart = ovStart - pieceStart
      const wantLen = ovEnd - ovStart
      if (span.isPad) continue // already zero-filled
      const bytes = await source.readFileRange(span.path, ovStart - span.offset, ovEnd - span.offset)
      if (!bytes) return null
      if (bytes.byteLength !== wantLen) {
        throw new BridgeTamperError('v1 mirror file chunk length mismatch')
      }
      pieceBuf.set(bytes, dstStart)
    }
  } else {
    const file = meta.files[fileIndex]
    if (!file) throw new Error('Unknown v1 file index')
    const fileStart = file.offset
    const fileEnd = file.offset + file.length
    if (pieceEnd <= fileStart || pieceStart >= fileEnd) {
      throw new Error('Piece does not overlap target file')
    }
    const needsPrefix = pieceStart < fileStart
    const needsSuffix = pieceEnd > fileEnd
    if ((needsPrefix || needsSuffix) && !edgeCache.loaded) {
      if (!source.edgeBlobHash || !/^[0-9a-f]{64}$/.test(source.edgeBlobHash)) return null
      const expected = hexToBytes(source.edgeBlobHash)
      const rawEdge = await blobStore.get(expected)
      if (!rawEdge) return null
      verifyRawSha256(expected, rawEdge, 'v1 edge_blob')
      edgeCache.loaded = decodeV1EdgeBlob(rawEdge)
    }
    if (needsPrefix) {
      const wantPre = fileStart - pieceStart
      const pre = edgeCache.loaded!.prefix
      if (pre.byteLength !== wantPre) {
        throw new BridgeTamperError('v1 edge_blob prefix length mismatch')
      }
      pieceBuf.set(pre, 0)
    }
    const ovStart = Math.max(pieceStart, fileStart)
    const ovEnd = Math.min(pieceEnd, fileEnd)
    const dstStart = ovStart - pieceStart
    const wantLen = ovEnd - ovStart
    const bytes = await source.readFileRange(ovStart - fileStart, ovEnd - fileStart)
    if (!bytes) return null
    if (bytes.byteLength !== wantLen) {
      throw new BridgeTamperError('v1 single-file mirror length mismatch')
    }
    pieceBuf.set(bytes, dstStart)
    if (needsSuffix) {
      const wantSuf = pieceEnd - fileEnd
      const suf = edgeCache.loaded!.suffix
      if (suf.byteLength !== wantSuf) {
        throw new BridgeTamperError('v1 edge_blob suffix length mismatch')
      }
      pieceBuf.set(suf, dstStart + wantLen)
    }
  }

  const actual = await sha1(pieceBuf)
  if (!bytesEqualAt(actual, meta.pieceHashes, pieceIndex * 20)) {
    throw new BridgeTamperError(`v1 piece ${pieceIndex} failed SHA-1 verification`)
  }
  return pieceBuf
}

/** Spot-check the first piece covering `fileIndex` via SHA-1 before accepting a v1 mirror. */
export async function verifyV1FirstPiece(
  blobStore: RawBlobStore,
  meta: ExitTorrentMetadata,
  fileIndex: number,
  source: V1MirrorSource,
): Promise<boolean> {
  const file = meta.files[fileIndex]
  if (!file) return false
  if (file.length === 0) return true
  const firstPiece = Math.floor(file.offset / meta.pieceLength)
  const got = await assembleAndVerifyV1Piece(blobStore, meta, fileIndex, source, firstPiece, {})
  return got !== null
}

/**
 * Read `[start, endInclusive]` of `fileIndex` from a v1 mirror, verifying EVERY covering piece
 * against its SHA-1 hash before returning bytes. Throws `BridgeTamperError` on any mismatch!
 */
export async function readVerifiedV1FileRange(
  blobStore: RawBlobStore,
  meta: ExitTorrentMetadata,
  fileIndex: number,
  source: V1MirrorSource,
  start: number,
  endInclusive: number,
): Promise<Uint8Array | null> {
  const file = meta.files[fileIndex]
  if (!file) throw new Error('Unknown v1 file index')
  if (file.length === 0) return new Uint8Array(0)
  if (start < 0 || endInclusive < start || endInclusive >= file.length) {
    throw new Error('v1 read range out of bounds')
  }
  const outLen = endInclusive - start + 1
  if (outLen > MAX_BRIDGE_READ_BYTES) throw new Error('v1 read range exceeds 16 MiB limit')

  const absStart = file.offset + start
  const absEndIncl = file.offset + endInclusive
  const firstPiece = Math.floor(absStart / meta.pieceLength)
  const lastPiece = Math.floor(absEndIncl / meta.pieceLength)

  const edgeCache: { loaded?: { prefix: Uint8Array; suffix: Uint8Array } } = {}
  const out = new Uint8Array(outLen)
  let writeOff = 0
  for (let p = firstPiece; p <= lastPiece; p++) {
    const pieceBytes = await assembleAndVerifyV1Piece(blobStore, meta, fileIndex, source, p, edgeCache)
    if (!pieceBytes) return null
    const pStart = p * meta.pieceLength
    const sliceStart = Math.max(0, absStart - pStart)
    const sliceEnd = Math.min(pieceBytes.byteLength, absEndIncl + 1 - pStart)
    const sub = pieceBytes.subarray(sliceStart, sliceEnd)
    out.set(sub, writeOff)
    writeOff += sub.byteLength
  }
  return out
}

// ---------------------------------------------------------------------------
// Anti-spam candidate ranking & session blacklist for v1 NIP-35 mirrors
// ---------------------------------------------------------------------------

export interface TorrentMirrorCandidate {
  pubkey: string
  nhash?: string
  btinfoHash?: string
  btinfoNhash?: string
  fileMirrors?: ReadonlyArray<{
    path: string
    nhash: string
    size: number
    edgeBlobHash?: string
  }>
  createdAt: number
  trustScore: number
  connectedFipsPeer?: boolean
  isLocal?: boolean
}

export class TorrentMirrorBlacklist {
  private readonly bannedPubkeys = new Set<string>()
  private readonly bannedPairs = new Set<string>()

  ban(pubkey: string, nhash?: string): void {
    const pk = pubkey.trim().toLowerCase()
    if (nhash && pk) {
      this.bannedPairs.add(`${pk}:${nhash.trim().toLowerCase()}`)
    }
    if (pk) this.bannedPubkeys.add(pk)
  }

  isBanned(pubkey: string, nhash?: string): boolean {
    const pk = pubkey.trim().toLowerCase()
    if (pk && this.bannedPubkeys.has(pk)) return true
    if (pk && nhash && this.bannedPairs.has(`${pk}:${nhash.trim().toLowerCase()}`)) return true
    return false
  }
}

export const sessionMirrorBlacklist = new TorrentMirrorBlacklist()

/**
 * Filter out deprioritized (`trustScore < 0`) and blacklisted candidates, then rank by
 * `(isLocal, connectedFipsPeer, trustScore, hasBtinfo, createdAt)` and cap to `maxCandidates` (3).
 */
export function rankMirrorCandidates(
  candidates: readonly TorrentMirrorCandidate[],
  blacklist: TorrentMirrorBlacklist = sessionMirrorBlacklist,
  maxCandidates = DEFAULT_MAX_HINT_CANDIDATES,
): TorrentMirrorCandidate[] {
  const filtered = candidates.filter((c) => {
    if (!c.isLocal && c.trustScore < 0) return false
    if (c.pubkey && blacklist.isBanned(c.pubkey, c.nhash)) return false
    return Boolean(c.nhash || c.btinfoNhash || c.btinfoHash || c.fileMirrors?.length)
  })

  filtered.sort((a, b) => {
    const loc = Number(Boolean(b.isLocal)) - Number(Boolean(a.isLocal))
    if (loc !== 0) return loc
    const fips = Number(Boolean(b.connectedFipsPeer)) - Number(Boolean(a.connectedFipsPeer))
    if (fips !== 0) return fips
    if (b.trustScore !== a.trustScore) return b.trustScore - a.trustScore
    const bi = Number(Boolean(b.btinfoNhash || b.btinfoHash)) - Number(Boolean(a.btinfoNhash || a.btinfoHash))
    if (bi !== 0) return bi
    return b.createdAt - a.createdAt
  })

  const out: TorrentMirrorCandidate[] = []
  const seen = new Set<string>()
  for (const c of filtered) {
    const key = `${c.nhash ?? ''}|${c.btinfoNhash ?? ''}|${c.btinfoHash ?? ''}|${c.fileMirrors?.[0]?.nhash ?? ''}`
    if (seen.has(key)) continue
    seen.add(key)
    out.push(c)
    if (out.length >= maxCandidates) break
  }
  return out
}
