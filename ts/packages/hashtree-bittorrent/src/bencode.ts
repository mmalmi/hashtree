import { sha256 } from '@noble/hashes/sha2.js'
import {
  MERKLE_BLOCK_SIZE,
  computeFileV2Hashes,
  isPow2,
} from './merkle.js'

/**
 * Minimal browser-safe bencode decoder and `.torrent` metainfo parser/creator.
 * Supports BEP-3 v1, BEP-52 v2, and BEP-47/BEP-52 hybrid torrents identically to Rust `hashtree-bittorrent`.
 */

export type BencodeValue =
  | number
  | Uint8Array
  | BencodeValue[]
  | { [key: string]: BencodeValue }

interface DecodeResult {
  value: BencodeValue
  next: number
  infoRange?: [number, number]
}

const decoder = new TextDecoder('utf-8', { fatal: false })

function bytesToString(bytes: Uint8Array): string {
  return decoder.decode(bytes)
}

const MAX_BENCODE_DEPTH = 64

function parseAt(buf: Uint8Array, offset: number, captureInfo: boolean, depth = 0): DecodeResult {
  if (depth > MAX_BENCODE_DEPTH) throw new Error('Bencode nesting too deep')
  if (offset >= buf.length) throw new Error('Unexpected end of bencode input')
  const tag = buf[offset]

  // Integer: i<num>e
  if (tag === 0x69) {
    let end = offset + 1
    while (end < buf.length && buf[end] !== 0x65) end++
    if (end >= buf.length) throw new Error('Unterminated bencode integer')
    const raw = bytesToString(buf.subarray(offset + 1, end))
    if (!/^-?(?:0|[1-9]\d*)$/.test(raw)) throw new Error('Invalid bencode integer')
    return { value: Number(raw), next: end + 1 }
  }

  // List: l<items>e
  if (tag === 0x6c) {
    const list: BencodeValue[] = []
    let pos = offset + 1
    while (pos < buf.length && buf[pos] !== 0x65) {
      const item = parseAt(buf, pos, false, depth + 1)
      list.push(item.value)
      pos = item.next
    }
    if (pos >= buf.length) throw new Error('Unterminated bencode list')
    return { value: list, next: pos + 1 }
  }

  // Dict: d<key><val>...e
  if (tag === 0x64) {
    const dict: Record<string, BencodeValue> = {}
    let pos = offset + 1
    let infoRange: [number, number] | undefined
    while (pos < buf.length && buf[pos] !== 0x65) {
      const keyRes = parseAt(buf, pos, false, depth + 1)
      if (!(keyRes.value instanceof Uint8Array)) throw new Error('Bencode dict key must be bytes')
      const key = bytesToString(keyRes.value)
      const valStart = keyRes.next
      const valRes = parseAt(buf, valStart, false, depth + 1)
      if (captureInfo && key === 'info') {
        infoRange = [valStart, valRes.next]
      }
      dict[key] = valRes.value
      pos = valRes.next
    }
    if (pos >= buf.length) throw new Error('Unterminated bencode dict')
    return { value: dict, next: pos + 1, infoRange }
  }

  // Byte string: <len>:<bytes>
  if (tag >= 0x30 && tag <= 0x39) {
    let colon = offset
    while (colon < buf.length && buf[colon] !== 0x3a) colon++
    if (colon >= buf.length) throw new Error('Invalid bencode byte string')
    const lenStr = bytesToString(buf.subarray(offset, colon))
    if (!/^\d+$/.test(lenStr)) throw new Error('Invalid bencode length')
    const len = Number(lenStr)
    const start = colon + 1
    const end = start + len
    if (end > buf.length) throw new Error('Truncated bencode byte string')
    return { value: buf.subarray(start, end), next: end }
  }

  throw new Error(`Unexpected bencode byte 0x${tag.toString(16)}`)
}

export function decodeBencode(bytes: Uint8Array): BencodeValue {
  return parseAt(bytes, 0, false).value
}

export function decodeBencodePrefix(bytes: Uint8Array, offset = 0): { value: BencodeValue; next: number } {
  const res = parseAt(bytes, offset, false)
  return { value: res.value, next: res.next }
}

export type BencodeEncodable =
  | number
  | string
  | Uint8Array
  | BencodeEncodable[]
  | { [key: string]: BencodeEncodable | undefined }

export function encodeBencode(value: BencodeEncodable): Uint8Array {
  if (typeof value === 'number') return encodeBencodeInt(value)
  if (typeof value === 'string') return encodeBencodeString(value)
  if (value instanceof Uint8Array) return encodeBencodeBytes(value)
  if (Array.isArray(value)) {
    return concatChunks([encoder.encode('l'), ...value.map((v) => encodeBencode(v)), encoder.encode('e')])
  }
  const keys = Object.keys(value).sort(compareUtf8Keys)
  const parts: Uint8Array[] = [encoder.encode('d')]
  for (const k of keys) {
    const v = value[k]
    if (v === undefined) continue
    parts.push(encodeBencodeString(k), encodeBencode(v))
  }
  parts.push(encoder.encode('e'))
  return concatChunks(parts)
}

export interface ParsedTorrentFileMeta {
  title: string
  infoHash: string
  infoHashV2?: string
  btinfoHash?: string
  rawInfoBytes?: Uint8Array
  isPrivate: boolean
  files: { path: string; size: number }[]
  totalSize: number
  trackers: string[]
  webSeeds: string[]
  comment: string
}

function asString(v: BencodeValue | undefined): string {
  return v instanceof Uint8Array ? bytesToString(v) : ''
}

function asDict(v: BencodeValue | undefined): Record<string, BencodeValue> | null {
  if (!v || typeof v !== 'object' || Array.isArray(v) || v instanceof Uint8Array) return null
  return v
}

function compareUtf8Keys(a: string, b: string): number {
  const ab = encoder.encode(a)
  const bb = encoder.encode(b)
  const n = Math.min(ab.length, bb.length)
  for (let i = 0; i < n; i++) {
    if (ab[i] !== bb[i]) return ab[i] - bb[i]
  }
  return ab.length - bb.length
}

function walkFileTree(
  tree: Record<string, BencodeValue>,
  prefix: readonly string[],
  out: { path: string; size: number }[],
  depth = 0,
): void {
  if (depth > 64) return
  for (const key of Object.keys(tree).sort(compareUtf8Keys)) {
    if (!key) continue
    const node = asDict(tree[key])
    if (!node) continue
    const leaf = asDict(node[''])
    if (leaf && Object.keys(node).length === 1) {
      const attr = asString(leaf.attr)
      if (attr.includes('l')) continue // symlink has zero payload
      const length =
        typeof leaf.length === 'number' && Number.isFinite(leaf.length) && leaf.length >= 0 ? leaf.length : 0
      out.push({ path: [...prefix, key].join('/'), size: length })
    } else {
      walkFileTree(node, [...prefix, key], out, depth + 1)
    }
  }
}

export async function parseTorrentFileBytes(bytes: Uint8Array): Promise<ParsedTorrentFileMeta> {
  if (bytes.byteLength > 20 * 1024 * 1024) {
    throw new Error('Torrent file is too large.')
  }
  const rootRes = parseAt(bytes, 0, true)
  const root = asDict(rootRes.value)
  const info = asDict(root?.info)
  if (!root || !info || !rootRes.infoRange) {
    throw new Error('Not a valid .torrent file.')
  }

  const [infoStart, infoEnd] = rootRes.infoRange
  const infoSlice = new Uint8Array(bytes.subarray(infoStart, infoEnd))
  const metaVersion = typeof info['meta version'] === 'number' ? info['meta version'] : 1
  const fileTree = asDict(info['file tree'])
  const hasV2 = metaVersion >= 2 && Boolean(fileTree)
  const hasV1 = info.pieces instanceof Uint8Array && info.pieces.length > 0

  let infoHash = ''
  let infoHashV2: string | undefined
  const sha256Digest = sha256(infoSlice)
  const btinfoHash = Array.from(sha256Digest, (b) => b.toString(16).padStart(2, '0')).join('')
  if (hasV2) {
    infoHashV2 = btinfoHash
  }
  if (hasV1 || !hasV2) {
    const digest = new Uint8Array(await crypto.subtle.digest('SHA-1', infoSlice))
    infoHash = Array.from(digest, (b) => b.toString(16).padStart(2, '0')).join('')
  } else if (infoHashV2) {
    // BEP 52: v2-only torrents use the 20-byte truncated SHA-256 hash as their swarm identifier.
    infoHash = infoHashV2.slice(0, 40)
  }

  const title = (asString(info['name.utf-8']) || asString(info.name)).trim() || 'Untitled torrent'
  const isPrivate = info.private === 1
  const files: { path: string; size: number }[] = []

  if (hasV2 && fileTree) {
    walkFileTree(fileTree, [], files)
  } else if (Array.isArray(info.files)) {
    for (const raw of info.files) {
      const f = asDict(raw)
      if (!f) continue
      const length = typeof f.length === 'number' && Number.isFinite(f.length) && f.length >= 0 ? f.length : 0
      const pathList = Array.isArray(f['path.utf-8']) ? f['path.utf-8'] : Array.isArray(f.path) ? f.path : []
      const parts = pathList.map(asString).filter(Boolean)
      if (!parts.length) continue
      // Skip BEP-47 padding files
      const attr = asString(f.attr)
      if (attr.includes('p') || parts[0] === '.pad') continue
      files.push({ path: parts.join('/'), size: length })
    }
  } else if (typeof info.length === 'number' && Number.isFinite(info.length) && info.length >= 0) {
    files.push({ path: title, size: info.length })
  }

  const totalSize = files.reduce((sum, f) => sum + f.size, 0)

  const trackerSet = new Set<string>()
  const announce = asString(root.announce).trim()
  if (announce) trackerSet.add(announce)
  if (Array.isArray(root['announce-list'])) {
    for (const tier of root['announce-list']) {
      if (Array.isArray(tier)) {
        for (const item of tier) {
          const u = asString(item).trim()
          if (u) trackerSet.add(u)
        }
      } else {
        const u = asString(tier).trim()
        if (u) trackerSet.add(u)
      }
    }
  }

  const webSeedSet = new Set<string>()
  const urlList = root['url-list']
  if (urlList instanceof Uint8Array) {
    const u = asString(urlList).trim()
    if (u) webSeedSet.add(u)
  } else if (Array.isArray(urlList)) {
    for (const item of urlList) {
      const u = asString(item).trim()
      if (u) webSeedSet.add(u)
    }
  }

  return {
    title,
    infoHash,
    ...(infoHashV2 ? { infoHashV2 } : {}),
    btinfoHash,
    rawInfoBytes: infoSlice,
    isPrivate,
    files,
    totalSize,
    trackers: [...trackerSet],
    webSeeds: [...webSeedSet],
    comment: asString(root['comment.utf-8']) || asString(root.comment),
  }
}

/**
 * Build a valid `.torrent` file from raw BEP-9 `info` dictionary bytes plus optional
 * trackers, webseeds, and comment without altering the infohash.
 */
export function buildDotTorrentBytes(input: {
  rawInfoBytes: Uint8Array
  trackers?: readonly string[]
  webSeeds?: readonly string[]
  comment?: string
}): Uint8Array {
  const trackers = [...new Set((input.trackers ?? []).map((t) => t.trim()).filter(Boolean))]
  const webSeeds = [...new Set((input.webSeeds ?? []).map((w) => w.trim()).filter(Boolean))]
  const entries: Array<[string, Uint8Array]> = []
  if (trackers.length > 0) {
    entries.push(['announce', encodeBencode(trackers[0])])
    if (trackers.length > 1) {
      entries.push(['announce-list', encodeBencode(trackers.map((t) => [t]))])
    }
  }
  if (input.comment?.trim()) {
    entries.push(['comment', encodeBencode(input.comment)])
  }
  entries.push(['created by', encodeBencode('Iris Torrents')])
  entries.push(['creation date', encodeBencode(Math.floor(Date.now() / 1000))])
  entries.push(['info', input.rawInfoBytes])
  if (webSeeds.length === 1) {
    entries.push(['url-list', encodeBencode(webSeeds[0])])
  } else if (webSeeds.length > 1) {
    entries.push(['url-list', encodeBencode(webSeeds)])
  }
  entries.sort((a, b) => compareUtf8Keys(a[0], b[0]))
  const parts: Uint8Array[] = [encoder.encode('d')]
  for (const [k, rawVal] of entries) {
    parts.push(encodeBencodeString(k), rawVal)
  }
  parts.push(encoder.encode('e'))
  return concatChunks(parts)
}

const encoder = new TextEncoder()

function concatChunks(chunks: readonly Uint8Array[]): Uint8Array {
  let total = 0
  for (const c of chunks) total += c.byteLength
  const out = new Uint8Array(total)
  let offset = 0
  for (const c of chunks) {
    out.set(c, offset)
    offset += c.byteLength
  }
  return out
}

function encodeBencodeBytes(bytes: Uint8Array): Uint8Array {
  const prefix = encoder.encode(`${bytes.byteLength}:`)
  const out = new Uint8Array(prefix.byteLength + bytes.byteLength)
  out.set(prefix, 0)
  out.set(bytes, prefix.byteLength)
  return out
}

function encodeBencodeString(str: string): Uint8Array {
  return encodeBencodeBytes(encoder.encode(str))
}

function encodeBencodeInt(n: number): Uint8Array {
  return encoder.encode(`i${Math.trunc(n)}e`)
}

const HASH_SLICE_BYTES = 1024 * 1024

function calcTorrentPieceLength(totalBytes: number): number {
  // Match standard BitTorrent / create-torrent piece-length sizing (min 16 KiB, max 4 MiB).
  const exp = Math.min(22, Math.floor(Math.log2(totalBytes < 1024 ? 1 : totalBytes / 1024) + 0.5))
  return Math.max(16_384, 1 << exp)
}

async function finalizeInfoHashFromPieces(
  name: string,
  files: readonly { path: string; size: number }[],
  pieceLength: number,
  piecesChunks: readonly Uint8Array[],
): Promise<string> {
  const pieces = concatChunks(piecesChunks)

  // Build canonical sorted-key BEP-3 `info` dictionary.
  const parts: Uint8Array[] = [encoder.encode('d')]
  if (files.length === 1) {
    parts.push(encodeBencodeString('length'), encodeBencodeInt(files[0].size))
    parts.push(encodeBencodeString('name'), encodeBencodeString(name || files[0].path))
    parts.push(encodeBencodeString('piece length'), encodeBencodeInt(pieceLength))
    parts.push(encodeBencodeString('pieces'), encodeBencodeBytes(pieces))
  } else {
    parts.push(encodeBencodeString('files'), encoder.encode('l'))
    for (const file of files) {
      parts.push(encoder.encode('d'))
      parts.push(encodeBencodeString('length'), encodeBencodeInt(file.size))
      parts.push(encodeBencodeString('path'), encoder.encode('l'))
      const segs = file.path.split('/').filter(Boolean)
      for (const seg of segs.length ? segs : ['file']) {
        parts.push(encodeBencodeString(seg))
      }
      parts.push(encoder.encode('ee'))
    }
    parts.push(encoder.encode('e'))
    parts.push(encodeBencodeString('name'), encodeBencodeString(name || 'Shared files'))
    parts.push(encodeBencodeString('piece length'), encodeBencodeInt(pieceLength))
    parts.push(encodeBencodeString('pieces'), encodeBencodeBytes(pieces))
  }
  parts.push(encoder.encode('e'))

  const infoBytes = new Uint8Array(concatChunks(parts))
  const digest = new Uint8Array(await crypto.subtle.digest('SHA-1', infoBytes))
  return Array.from(digest, (b) => b.toString(16).padStart(2, '0')).join('')
}

/**
 * Compute a standards-compliant BitTorrent v1 SHA-1 infohash for in-memory buffers
 * entirely client-side using WebCrypto (zero trackers, zero network calls).
 */
export async function computeInfoHashForFiles(
  name: string,
  files: readonly { path: string; data: Uint8Array }[],
): Promise<string> {
  if (!files.length) throw new Error('Choose at least one file.')
  const totalBytes = files.reduce((sum, f) => sum + f.data.byteLength, 0)
  const pieceLength = calcTorrentPieceLength(totalBytes)

  // Hash concatenated file payload in pieceLength slices (BEP-3).
  const piecesChunks: Uint8Array[] = []
  const buffer = new Uint8Array(pieceLength)
  let filled = 0
  for (const file of files) {
    let offset = 0
    while (offset < file.data.byteLength) {
      const take = Math.min(pieceLength - filled, file.data.byteLength - offset)
      buffer.set(file.data.subarray(offset, offset + take), filled)
      filled += take
      offset += take
      if (filled === pieceLength) {
        const digest = new Uint8Array(await crypto.subtle.digest('SHA-1', buffer))
        piecesChunks.push(digest)
        filled = 0
      }
    }
  }
  if (filled > 0) {
    const tail = new Uint8Array(buffer.subarray(0, filled))
    const digest = new Uint8Array(await crypto.subtle.digest('SHA-1', tail))
    piecesChunks.push(digest)
  }

  return finalizeInfoHashFromPieces(
    name,
    files.map((f) => ({ path: f.path, size: f.data.byteLength })),
    pieceLength,
    piecesChunks,
  )
}

/**
 * Streaming BitTorrent v1 SHA-1 infohash computation for browser `File` / `Blob` inputs.
 * Reads in bounded 1 MiB slices so large multi-hundred-MB uploads stay in constant memory.
 */
export async function computeInfoHashForBlobs(
  name: string,
  files: readonly { path: string; blob: Blob }[],
): Promise<string> {
  if (!files.length) throw new Error('Choose at least one file.')
  const totalBytes = files.reduce((sum, f) => sum + f.blob.size, 0)
  const pieceLength = calcTorrentPieceLength(totalBytes)

  const piecesChunks: Uint8Array[] = []
  const buffer = new Uint8Array(pieceLength)
  let filled = 0
  for (const file of files) {
    let fileOffset = 0
    while (fileOffset < file.blob.size) {
      const sliceEnd = Math.min(file.blob.size, fileOffset + HASH_SLICE_BYTES)
      const chunk = new Uint8Array(await file.blob.slice(fileOffset, sliceEnd).arrayBuffer())
      fileOffset = sliceEnd
      let chunkOffset = 0
      while (chunkOffset < chunk.byteLength) {
        const take = Math.min(pieceLength - filled, chunk.byteLength - chunkOffset)
        buffer.set(chunk.subarray(chunkOffset, chunkOffset + take), filled)
        filled += take
        chunkOffset += take
        if (filled === pieceLength) {
          const digest = new Uint8Array(await crypto.subtle.digest('SHA-1', buffer))
          piecesChunks.push(digest)
          filled = 0
        }
      }
    }
  }
  if (filled > 0) {
    const tail = new Uint8Array(buffer.subarray(0, filled))
    const digest = new Uint8Array(await crypto.subtle.digest('SHA-1', tail))
    piecesChunks.push(digest)
  }

  return finalizeInfoHashFromPieces(
    name,
    files.map((f) => ({ path: f.path, size: f.blob.size })),
    pieceLength,
    piecesChunks,
  )
}

export interface HybridTorrentFileBuild {
  path: string
  size: number
  piecesRoot?: Uint8Array
  pieceLayer?: Uint8Array
  blockHashes: Uint8Array[]
}

export interface HybridTorrentBuildResult {
  infoHash: string
  infoHashV2: string
  btinfoHash: string
  infoBytes: Uint8Array
  torrentBytes: Uint8Array
  pieceLength: number
  files: HybridTorrentFileBuild[]
}

export interface HybridBuildOptions {
  /** Override power-of-two piece length in [16 KiB, 16 MiB]. */
  pieceLength?: number
  /** Optional per-16-KiB-block callback invoked during the single streaming pass (for zero-copy/IDB BEP 52 indexing). */
  onBlock?: (info: {
    fileIndex: number
    blockIndex: number
    offset: number
    length: number
    hash: Uint8Array
    bytes: Uint8Array
  }) => void | Promise<void>
}

function bytesToHexLower(bytes: Uint8Array): string {
  let out = ''
  for (let i = 0; i < bytes.length; i++) out += bytes[i].toString(16).padStart(2, '0')
  return out
}

function compareBytes(a: Uint8Array, b: Uint8Array): number {
  const n = Math.min(a.length, b.length)
  for (let i = 0; i < n; i++) {
    if (a[i] !== b[i]) return a[i] - b[i]
  }
  return a.length - b.length
}

function insertV2TreeEntry(
  tree: { [key: string]: BencodeEncodable },
  segments: readonly string[],
  length: number,
  piecesRoot?: Uint8Array,
): void {
  if (segments.length === 1) {
    const leafMeta: { [key: string]: BencodeEncodable } = { length }
    if (piecesRoot) leafMeta['pieces root'] = piecesRoot
    tree[segments[0]] = { '': leafMeta }
  } else {
    const head = segments[0]
    const existing = tree[head]
    const sub: { [key: string]: BencodeEncodable } =
      existing && typeof existing === 'object' && !Array.isArray(existing) && !(existing instanceof Uint8Array)
        ? (existing as { [key: string]: BencodeEncodable })
        : {}
    tree[head] = sub
    insertV2TreeEntry(sub, segments.slice(1), length, piecesRoot)
  }
}

function encodeHybridTorrentRoot(
  infoBytes: Uint8Array,
  pieceLayers: ReadonlyArray<{ root: Uint8Array; layer: Uint8Array }>,
): Uint8Array {
  const parts: Uint8Array[] = [encoder.encode('d')]
  parts.push(encodeBencodeString('info'), infoBytes)
  if (pieceLayers.length > 0) {
    // BEP 52 `piece layers` is a bencode dict keyed by raw 32-byte pieces roots sorted lexicographically.
    const sorted = [...pieceLayers].sort((a, b) => compareBytes(a.root, b.root))
    const seen = new Set<string>()
    parts.push(encodeBencodeString('piece layers'), encoder.encode('d'))
    for (const item of sorted) {
      const hex = bytesToHexLower(item.root)
      if (seen.has(hex)) continue
      seen.add(hex)
      parts.push(encodeBencodeBytes(item.root), encodeBencodeBytes(item.layer))
    }
    parts.push(encoder.encode('e'))
  }
  parts.push(encoder.encode('e'))
  return concatChunks(parts)
}

async function buildHybridTorrentFromStreamReaders(
  name: string,
  entries: ReadonlyArray<{
    path: string
    size: number
    readSlice: (start: number, end: number) => Promise<Uint8Array>
  }>,
  options: HybridBuildOptions = {},
): Promise<HybridTorrentBuildResult> {
  if (!entries.length) throw new Error('Choose at least one file.')
  const totalBytes = entries.reduce((sum, f) => sum + f.size, 0)
  if (totalBytes <= 0) throw new Error('Cannot create torrent from only empty files.')

  const pieceLength = options.pieceLength ?? calcTorrentPieceLength(totalBytes)
  if (pieceLength < MERKLE_BLOCK_SIZE || pieceLength > 16 * 1024 * 1024 || !isPow2(pieceLength)) {
    throw new Error('Piece length must be a power of two between 16 KiB and 16 MiB.')
  }

  const normalizedPaths = entries.map((e) => {
    const segs = e.path.split('/').filter(Boolean)
    return segs.length ? segs : ['file']
  })
  const isSingle = entries.length === 1 && normalizedPaths[0].length === 1
  const rootName = isSingle
    ? (name.trim() || normalizedPaths[0][0])
    : (name.trim() || 'Shared files')

  const v1PiecesChunks: Uint8Array[] = []
  const v1Buf = new Uint8Array(pieceLength)
  let v1Filled = 0
  const v1FilesList: BencodeEncodable[] = []
  const v2FileTree: { [key: string]: BencodeEncodable } = {}
  const pieceLayers: Array<{ root: Uint8Array; layer: Uint8Array }> = []
  const builtFiles: HybridTorrentFileBuild[] = []

  // Ensure read slice is an exact multiple of 16 KiB so block hashing needs zero cross-slice buffering!
  const readChunkSize = Math.max(pieceLength, HASH_SLICE_BYTES)

  for (let idx = 0; idx < entries.length; idx++) {
    const entry = entries[idx]
    const segs = normalizedPaths[idx]
    const blockHashes: Uint8Array[] = []
    let blockIndex = 0
    let fileOffset = 0

    while (fileOffset < entry.size) {
      const sliceEnd = Math.min(entry.size, fileOffset + readChunkSize)
      const chunk = await entry.readSlice(fileOffset, sliceEnd)

      // 1. BEP 52 16 KiB block hashes (and optional callback for zero-copy/IDB indexing)
      for (let off = 0; off < chunk.byteLength; off += MERKLE_BLOCK_SIZE) {
        const end = Math.min(chunk.byteLength, off + MERKLE_BLOCK_SIZE)
        const block = chunk.subarray(off, end)
        const hash = sha256(block)
        blockHashes.push(hash)
        if (options.onBlock) {
          await options.onBlock({
            fileIndex: idx,
            blockIndex,
            offset: fileOffset + off,
            length: block.byteLength,
            hash,
            bytes: block,
          })
        }
        blockIndex += 1
      }

      // 2. BEP 3 v1 SHA-1 pieces
      let chunkOff = 0
      while (chunkOff < chunk.byteLength) {
        const take = Math.min(pieceLength - v1Filled, chunk.byteLength - chunkOff)
        v1Buf.set(chunk.subarray(chunkOff, chunkOff + take), v1Filled)
        v1Filled += take
        chunkOff += take
        if (v1Filled === pieceLength) {
          v1PiecesChunks.push(new Uint8Array(await crypto.subtle.digest('SHA-1', v1Buf)))
          v1Filled = 0
        }
      }

      fileOffset = sliceEnd
    }

    let piecesRoot: Uint8Array | undefined
    let pieceLayer: Uint8Array | undefined
    if (entry.size > 0) {
      const v2 = computeFileV2Hashes(blockHashes, entry.size, pieceLength)
      piecesRoot = v2.piecesRoot
      pieceLayer = v2.pieceLayer
      if (pieceLayer) {
        pieceLayers.push({ root: piecesRoot, layer: pieceLayer })
      }
    }
    const v2Segs = isSingle ? [rootName] : segs
    insertV2TreeEntry(v2FileTree, v2Segs, entry.size, piecesRoot)

    builtFiles.push({
      path: segs.join('/'),
      size: entry.size,
      ...(piecesRoot ? { piecesRoot } : {}),
      ...(pieceLayer ? { pieceLayer } : {}),
      blockHashes,
    })

    if (!isSingle) {
      v1FilesList.push({
        length: entry.size,
        path: segs,
      })
      // BEP 47 padding after non-final unaligned files so every real file starts on a piece boundary.
      if (v1Filled > 0 && idx + 1 < entries.length) {
        const padLen = pieceLength - v1Filled
        v1Buf.fill(0, v1Filled, pieceLength)
        v1PiecesChunks.push(new Uint8Array(await crypto.subtle.digest('SHA-1', v1Buf)))
        v1Filled = 0
        v1FilesList.push({
          attr: 'p',
          length: padLen,
          path: ['.pad', String(padLen)],
        })
      }
    }
  }

  if (v1Filled > 0) {
    const tail = new Uint8Array(v1Buf.subarray(0, v1Filled))
    v1PiecesChunks.push(new Uint8Array(await crypto.subtle.digest('SHA-1', tail)))
    v1Filled = 0
  }

  const infoDict: { [key: string]: BencodeEncodable } = {
    'file tree': v2FileTree,
    'meta version': 2,
    name: rootName,
    'piece length': pieceLength,
    pieces: concatChunks(v1PiecesChunks),
  }
  if (isSingle) {
    infoDict.length = entries[0].size
  } else {
    infoDict.files = v1FilesList
  }

  const infoBytes = encodeBencode(infoDict)
  const sha1Digest = new Uint8Array(await crypto.subtle.digest('SHA-1', new Uint8Array(infoBytes)))
  const infoHash = bytesToHexLower(sha1Digest)
  const infoHashV2 = bytesToHexLower(sha256(infoBytes))
  const torrentBytes = encodeHybridTorrentRoot(infoBytes, pieceLayers)

  return {
    infoHash,
    infoHashV2,
    btinfoHash: infoHashV2,
    infoBytes,
    torrentBytes,
    pieceLength,
    files: builtFiles,
  }
}

/**
 * Create a standards-compliant BEP-3 + BEP-47 + BEP-52 **hybrid (v1 + v2)** torrent from
 * in-memory buffers (bit-for-bit interoperable with Rust `hashtree-bittorrent`).
 */
export async function computeHybridTorrentForFiles(
  name: string,
  files: readonly { path: string; data: Uint8Array }[],
  options: HybridBuildOptions = {},
): Promise<HybridTorrentBuildResult> {
  return buildHybridTorrentFromStreamReaders(
    name,
    files.map((f) => ({
      path: f.path,
      size: f.data.byteLength,
      readSlice: async (start, end) => f.data.subarray(start, end),
    })),
    options,
  )
}

/**
 * Streaming BEP-3 + BEP-47 + BEP-52 **hybrid (v1 + v2)** torrent creator for browser `File`/`Blob`
 * inputs. Stays in bounded constant memory even for multi-GB files.
 */
export async function computeHybridTorrentForBlobs(
  name: string,
  files: readonly { path: string; blob: Blob }[],
  options: HybridBuildOptions = {},
): Promise<HybridTorrentBuildResult> {
  return buildHybridTorrentFromStreamReaders(
    name,
    files.map((f) => ({
      path: f.path,
      size: f.blob.size,
      readSlice: async (start, end) => new Uint8Array(await f.blob.slice(start, end).arrayBuffer()),
    })),
    options,
  )
}
