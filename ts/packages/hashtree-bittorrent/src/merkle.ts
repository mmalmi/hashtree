import { sha256 } from '@noble/hashes/sha2.js'

export const MERKLE_BLOCK_SIZE = 16_384
export const HASH_CHUNK_MAX = 512

export const ZERO_HASH = new Uint8Array(32)
const PAIR_BUF = new Uint8Array(64)
const PAD_CACHE: Uint8Array[] = [ZERO_HASH]

function toHex32(bytes: Uint8Array): string {
  let out = ''
  for (let i = 0; i < bytes.length; i++) out += bytes[i].toString(16).padStart(2, '0')
  return out
}

export function nextPow2(n: number): number {
  if (n <= 1) return 1
  let p = 1
  while (p < n) p <<= 1
  return p
}

export function isPow2(n: number): boolean {
  return n >= 1 && (n & (n - 1)) === 0
}

export function log2Pow2(n: number): number {
  let k = 0
  let v = n
  while (v > 1) {
    v >>>= 1
    k++
  }
  return k
}

export function sha256Pair(left: Uint8Array, right: Uint8Array): Uint8Array {
  PAIR_BUF.set(left, 0)
  PAIR_BUF.set(right, 32)
  return sha256(PAIR_BUF)
}

/**
 * Pad hash at `height` layers above the 16 KiB block-leaf layer (BEP 52).
 * height = 0 -> 32 zero bytes; height = k -> SHA-256(pad(k-1) || pad(k-1)).
 */
export function merklePadHash(height: number): Uint8Array {
  while (PAD_CACHE.length <= height) {
    const prev = PAD_CACHE[PAD_CACHE.length - 1]
    PAD_CACHE.push(sha256Pair(prev, prev))
  }
  return PAD_CACHE[height]
}

export function hashesEqual32(a: Uint8Array, b: Uint8Array): boolean {
  if (a.length !== 32 || b.length !== 32) return false
  let diff = 0
  for (let i = 0; i < 32; i++) diff |= a[i] ^ b[i]
  return diff === 0
}

/**
 * Compute the BEP 52 Merkle root of `leaves` padded out to `paddedLeafCount`
 * (a power of 2 >= leaves.length) using `padHash` for missing right-hand slots.
 */
export function computeMerkleRoot(
  leaves: readonly Uint8Array[],
  paddedLeafCount = nextPow2(leaves.length),
  padHash: Uint8Array = ZERO_HASH,
): Uint8Array {
  if (leaves.length === 0) return new Uint8Array(ZERO_HASH)
  const target = Math.max(1, nextPow2(Math.max(leaves.length, paddedLeafCount)))
  if (target === 1) return new Uint8Array(leaves[0])

  let level: Uint8Array[] = leaves.slice()
  let levelWidth = target
  let curPad = padHash

  while (levelWidth > 1) {
    const next: Uint8Array[] = []
    const pairs = Math.floor(level.length / 2)
    for (let i = 0; i < pairs; i++) {
      next.push(sha256Pair(level[i * 2], level[i * 2 + 1]))
    }
    if ((level.length & 1) === 1) {
      next.push(sha256Pair(level[level.length - 1], curPad))
    }
    curPad = sha256Pair(curPad, curPad)
    level = next
    levelWidth >>>= 1
  }
  return level[0]
}

/**
 * Compute the BEP 52 Merkle root of `leaves` padded to `paddedLeafCount` with `padHash`,
 * recording every non-padding 64-byte internal node (`left || right`) keyed by parent 64-hex.
 */
export function computeMerkleRootRecording(
  leaves: readonly Uint8Array[],
  paddedLeafCount: number,
  padHash: Uint8Array,
  nodesOut: Map<string, Uint8Array>,
): Uint8Array {
  if (leaves.length === 0) {
    let cur: Uint8Array = padHash
    let width = Math.max(1, nextPow2(paddedLeafCount))
    while (width > 1) {
      cur = sha256Pair(cur, cur)
      width >>>= 1
    }
    return new Uint8Array(cur)
  }
  const target = Math.max(1, nextPow2(Math.max(leaves.length, paddedLeafCount)))
  if (target === 1) return new Uint8Array(leaves[0])

  let level: Uint8Array[] = leaves.slice()
  let levelWidth = target
  let curPad: Uint8Array = padHash

  while (levelWidth > 1) {
    const next: Uint8Array[] = []
    const pairs = Math.floor(level.length / 2)
    for (let i = 0; i < pairs; i++) {
      const left = level[i * 2]
      const right = level[i * 2 + 1]
      const parent = sha256Pair(left, right)
      if (!hashesEqual32(left, curPad) || !hashesEqual32(right, curPad)) {
        const node = new Uint8Array(64)
        node.set(left, 0)
        node.set(right, 32)
        nodesOut.set(toHex32(parent), node)
      }
      next.push(parent)
    }
    if ((level.length & 1) === 1) {
      const left = level[level.length - 1]
      const right = curPad
      const parent = sha256Pair(left, right)
      if (!hashesEqual32(left, curPad) || !hashesEqual32(right, curPad)) {
        const node = new Uint8Array(64)
        node.set(left, 0)
        node.set(right, 32)
        nodesOut.set(toHex32(parent), node)
      }
      next.push(parent)
    }
    curPad = sha256Pair(curPad, curPad)
    level = next
    levelWidth >>>= 1
  }
  return level[0]
}

/**
 * Compute `(piecesRoot, optional pieceLayer)` for a non-empty file from its 16 KiB block hashes
 * (exact BEP 52 match to Rust `compute_file_v2_hashes`).
 */
export function computeFileV2Hashes(
  blockHashes: readonly Uint8Array[],
  fileLength: number,
  pieceLength: number,
): { piecesRoot: Uint8Array; pieceLayer?: Uint8Array } {
  if (fileLength <= 0 || blockHashes.length === 0) {
    throw new Error('Empty file has no BEP 52 pieces root')
  }
  const blocksPerPiece = pieceLength / MERKLE_BLOCK_SIZE
  const pieceLayerHeight = log2Pow2(blocksPerPiece)
  if (fileLength <= pieceLength) {
    return {
      piecesRoot: computeMerkleRoot(blockHashes, nextPow2(blockHashes.length), ZERO_HASH),
    }
  }
  const pieceHashes: Uint8Array[] = []
  for (let i = 0; i < blockHashes.length; i += blocksPerPiece) {
    const chunk = blockHashes.slice(i, i + blocksPerPiece)
    pieceHashes.push(computeMerkleRoot(chunk, blocksPerPiece, ZERO_HASH))
  }
  const pieceLevelSize = nextPow2(pieceHashes.length)
  const piecesRoot = computeMerkleRoot(pieceHashes, pieceLevelSize, merklePadHash(pieceLayerHeight))
  const pieceLayer = new Uint8Array(pieceHashes.length * 32)
  for (let i = 0; i < pieceHashes.length; i++) {
    pieceLayer.set(pieceHashes[i], i * 32)
  }
  return { piecesRoot, pieceLayer }
}

/**
 * Compute the BEP 52 SHA-256 Merkle hash for a piece's raw bytes.
 * - For single-piece files (`isSinglePieceFile === true`), leaves pad to nextPow2(blocksInPiece).
 * - For multi-piece files (`isSinglePieceFile === false`), leaves pad to `blocksPerPiece`.
 */
export function computePieceMerkleHash(
  pieceBytes: Uint8Array,
  blocksPerPiece: number,
  isSinglePieceFile: boolean,
): Uint8Array {
  const blockHashes: Uint8Array[] = []
  for (let off = 0; off < pieceBytes.length; off += MERKLE_BLOCK_SIZE) {
    const end = Math.min(pieceBytes.length, off + MERKLE_BLOCK_SIZE)
    blockHashes.push(sha256(pieceBytes.subarray(off, end)))
  }
  const leafCount = isSinglePieceFile ? nextPow2(blockHashes.length) : blocksPerPiece
  return computeMerkleRoot(blockHashes, leafCount, ZERO_HASH)
}

export interface HashRequestSpec {
  fileRoot: Uint8Array
  base: number
  index: number
  count: number
  proofLayers: number
}

/**
 * Sparse on-demand BEP 52 Merkle hash verifier for a single non-empty file.
 * Verifies incoming `hashes` wire messages (and optional `.torrent` piece layers)
 * directly against `piecesRoot` without allocating full multi-GB block trees.
 */
export class FileMerkleVerifier {
  readonly piecesRoot: Uint8Array
  readonly fileLength: number
  readonly pieceLength: number
  readonly blocksPerPiece: number
  readonly pieceLayer: number
  readonly numBlocks: number
  readonly treeLeaves: number
  readonly numLayers: number
  readonly fileNumPieces: number
  readonly pieceLevelSize: number
  readonly needsPieceLayer: boolean

  private readonly pieceHashes = new Map<number, Uint8Array>()
  private readonly verifiedNodes = new Map<string, Uint8Array>()

  constructor(piecesRoot: Uint8Array, fileLength: number, pieceLength: number) {
    if (piecesRoot.length !== 32) throw new Error('BEP 52 pieces root must be 32 bytes')
    if (pieceLength < MERKLE_BLOCK_SIZE || pieceLength % MERKLE_BLOCK_SIZE !== 0 || !isPow2(pieceLength / MERKLE_BLOCK_SIZE)) {
      throw new Error('BEP 52 piece length must be a power-of-two multiple of 16 KiB')
    }
    this.piecesRoot = new Uint8Array(piecesRoot)
    this.fileLength = fileLength
    this.pieceLength = pieceLength
    this.blocksPerPiece = pieceLength / MERKLE_BLOCK_SIZE
    this.pieceLayer = log2Pow2(this.blocksPerPiece)
    this.numBlocks = Math.max(1, Math.ceil(fileLength / MERKLE_BLOCK_SIZE))
    this.treeLeaves = nextPow2(this.numBlocks)
    this.numLayers = log2Pow2(this.treeLeaves)
    this.fileNumPieces = Math.max(1, Math.ceil(fileLength / pieceLength))
    this.needsPieceLayer = fileLength > pieceLength
    this.pieceLevelSize = this.needsPieceLayer ? this.treeLeaves >>> this.pieceLayer : 1

    if (!this.needsPieceLayer) {
      this.pieceHashes.set(0, this.piecesRoot)
    }
  }

  hasPieceHash(relPiece: number): boolean {
    if (relPiece < 0 || relPiece >= this.fileNumPieces) return false
    return this.pieceHashes.has(relPiece)
  }

  getPieceHash(relPiece: number): Uint8Array | null {
    return this.pieceHashes.get(relPiece) ?? null
  }

  /** Authenticated 64-byte BEP 52 internal Merkle nodes (`parentHex -> left||right`). */
  getVerifiedInternalNodes(): ReadonlyMap<string, Uint8Array> {
    return this.verifiedNodes
  }

  /**
   * Build the BEP 52 `hash_request` covering `relPiece` at the piece layer.
   * Returns null if the piece hash is already verified.
   */
  buildPieceHashRequest(relPiece: number): HashRequestSpec | null {
    if (relPiece < 0 || relPiece >= this.fileNumPieces) return null
    if (this.pieceHashes.has(relPiece)) return null
    if (!this.needsPieceLayer) return null

    const chunkIndex = Math.floor(relPiece / HASH_CHUNK_MAX) * HASH_CHUNK_MAX
    const remaining = this.fileNumPieces - chunkIndex
    const count = Math.min(this.pieceLevelSize, Math.min(HASH_CHUNK_MAX, Math.max(2, nextPow2(remaining))))
    const layersAboveBase = this.numLayers - this.pieceLayer
    const proofLayers = count >= this.pieceLevelSize ? 0 : layersAboveBase - 1

    return {
      fileRoot: this.piecesRoot,
      base: this.pieceLayer,
      index: chunkIndex,
      count,
      proofLayers,
    }
  }

  /**
   * Validate and store a full `.torrent` `piece layers` buffer for this file.
   */
  loadPieceLayer(bytes: Uint8Array): boolean {
    if (!this.needsPieceLayer) {
      return bytes.length === 32 && hashesEqual32(bytes, this.piecesRoot)
    }
    if (bytes.length !== this.fileNumPieces * 32) return false
    const hashes: Uint8Array[] = []
    for (let i = 0; i < this.fileNumPieces; i++) {
      hashes.push(bytes.subarray(i * 32, (i + 1) * 32))
    }
    const newNodes = new Map<string, Uint8Array>()
    const root = computeMerkleRootRecording(
      hashes,
      this.pieceLevelSize,
      merklePadHash(this.pieceLayer),
      newNodes,
    )
    if (!hashesEqual32(root, this.piecesRoot)) return false
    for (const [k, v] of newNodes) this.verifiedNodes.set(k, v)
    for (let i = 0; i < hashes.length; i++) {
      this.pieceHashes.set(i, new Uint8Array(hashes[i]))
    }
    return true
  }

  /**
   * Verify and ingest a BEP 52 `hashes` wire response (message ID 22).
   * Returns true if the hashes + uncle proof authenticate cleanly to `piecesRoot`.
   */
  addHashesResponse(
    base: number,
    index: number,
    count: number,
    proofLayers: number,
    payloadHashes: Uint8Array,
  ): boolean {
    if (!this.needsPieceLayer) return false
    if (base !== this.pieceLayer) return false
    if (count < 2 || count > 8192 || !isPow2(count)) return false
    if (index < 0 || index % count !== 0 || index + count > this.pieceLevelSize) return false
    const layersAboveBase = this.numLayers - base
    if (proofLayers < 0 || proofLayers >= layersAboveBase) return false

    const baseTreeLayers = log2Pow2(count) - 1
    const expectedUncles = Math.max(0, proofLayers - baseTreeLayers)
    if (payloadHashes.length !== (count + expectedUncles) * 32) return false

    const baseHashes: Uint8Array[] = []
    for (let i = 0; i < count; i++) {
      baseHashes.push(payloadHashes.subarray(i * 32, (i + 1) * 32))
    }

    const newNodes = new Map<string, Uint8Array>()
    let cur = computeMerkleRootRecording(baseHashes, count, merklePadHash(base), newNodes)
    const subRootDepth = log2Pow2(count)
    let curLayer = layersAboveBase - subRootDepth
    let nodePos = index >>> subRootDepth

    // Must supply enough uncle hashes to reach the root (layer 0).
    if (curLayer !== expectedUncles) return false

    for (let u = 0; u < expectedUncles; u++) {
      const uncle = payloadHashes.subarray((count + u) * 32, (count + u + 1) * 32)
      const left = (nodePos & 1) === 0 ? cur : uncle
      const right = (nodePos & 1) === 0 ? uncle : cur
      cur = sha256Pair(left, right)
      const pairNode = new Uint8Array(64)
      pairNode.set(left, 0)
      pairNode.set(right, 32)
      newNodes.set(toHex32(cur), pairNode)
      nodePos >>>= 1
      curLayer--
    }

    if (curLayer !== 0 || !hashesEqual32(cur, this.piecesRoot)) {
      return false
    }

    for (const [k, v] of newNodes) this.verifiedNodes.set(k, v)
    const validEnd = Math.min(this.fileNumPieces, index + count)
    for (let p = index; p < validEnd; p++) {
      this.pieceHashes.set(p, new Uint8Array(baseHashes[p - index]))
    }
    return true
  }

  /**
   * Verify a complete piece's payload bytes against its authenticated Merkle piece hash.
   * Returns 'ok', 'mismatch', or 'missing-hash' if the piece hash hasn't been fetched yet.
   */
  verifyPieceData(relPiece: number, pieceBytes: Uint8Array): 'ok' | 'mismatch' | 'missing-hash' {
    const expected = this.pieceHashes.get(relPiece)
    if (!expected) return 'missing-hash'
    const actual = computePieceMerkleHash(pieceBytes, this.blocksPerPiece, !this.needsPieceLayer)
    return hashesEqual32(actual, expected) ? 'ok' : 'mismatch'
  }
}
