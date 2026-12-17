import { sha256 } from '@noble/hashes/sha2.js'
import { bytesToHex, hexToBytes } from '@noble/hashes/utils.js'
import { decodeBencode, decodeBencodePrefix, encodeBencode, type BencodeValue } from './bencode.js'
import { DEFAULT_DHT_BOOTSTRAP_NODES, isRoutableIpv4, KademliaLookup } from './dht.js'
import { FileMerkleVerifier, hashesEqual32, type HashRequestSpec } from './merkle.js'
import {
  formatIpv4,
  ipKey,
  parseIpv4,
  type NetTransport,
  type TcpSocket,
} from '@hashtree/nvpn-exit'

const BLOCK_SIZE = 16_384
const METADATA_PIECE_SIZE = 16_384
const MAX_METADATA_SIZE = 4 * 1024 * 1024
const MAX_PEERS_CONNECTED = 10
const MAX_PEERS_DIALING = 16
const MIN_REQUESTS_PER_PEER = 12
const INITIAL_PROBE_REQUESTS = 4
const MAX_REQUESTS_PER_PEER_CAP = 48
const SNUBBED_REQUESTS_PER_PEER = 2
const STREAM_LOOKAHEAD_PIECES = 3
const STREAM_LOOKAHEAD_BYTES = 16 * 1024 * 1024
const MAX_PROBE_LOOKAHEAD_PIECES = 8
const MAX_PROBE_LOOKAHEAD_BYTES = 24 * 1024 * 1024
const PIECE_CACHE_MAX_BYTES = 48 * 1024 * 1024
const PIECE_CACHE_ADAPTIVE_CAP_BYTES = 96 * 1024 * 1024
const KEEPALIVE_INTERVAL_MS = 55_000
const HANDSHAKE_TIMEOUT_MS = 8_000
const CHOKED_EVICT_MS = 20_000
const SNUB_TIMEOUT_MS = 10_000
const UNPROVEN_SNUB_MS = 1_200
const BLOCK_RETRY_MS = 5_000
const ENDGAME_GRACE_MS = 1_500
const HASH_REQUEST_RETRY_MS = 3_000
const MAX_SMART_BAN_PIECES = 16

const FALLBACK_UDP_TRACKERS: readonly string[] = [
  'udp://tracker.opentrackr.org:1337/announce',
  'udp://open.stealth.si:80/announce',
  'udp://tracker.torrent.eu.org:451/announce',
  'udp://exodus.desync.com:6969/announce',
]

const PROTOCOL_STR = new TextEncoder().encode('BitTorrent protocol')
const EMPTY_BYTES = new Uint8Array(0)
const TEXT_DEC = new TextDecoder('utf-8', { fatal: false })
const TEXT_ENC = new TextEncoder()
const BASE32_ALPHABET = 'ABCDEFGHIJKLMNOPQRSTUVWXYZ234567'

export interface ExitTorrentFileEntry {
  index: number
  name: string
  path: string
  length: number
  offset: number
  piecesRoot?: Uint8Array // 32B BEP 52 Merkle root for non-empty v2 files
}

interface V2PieceRef {
  fileIndex: number
  relPiece: number
  pieceLength: number // BEP 52 piece_size2 (excludes trailing pad zeroes)
}

interface RawSpanFile {
  path: string
  length: number
  offset: number
  isPad: boolean
}

export interface ExitTorrentMetadata {
  version: 'v1' | 'v2' | 'hybrid'
  infoHashV2?: string
  name: string
  isPrivate: boolean
  pieceLength: number
  totalLength: number
  numPieces: number
  pieceHashes: Uint8Array | null // 20 * numPieces for v1 & hybrid, null for v2-only
  files: ExitTorrentFileEntry[]
  /** Full physical layout including pad files (used for BEP 19 WebSeed piece byte mapping). */
  rawSpanFiles: RawSpanFile[]
  /** BEP 52 Merkle verifiers keyed by ExitTorrentFileEntry.index. */
  v2Verifiers: Map<number, FileMerkleVerifier>
  /** Piece index -> BEP 52 file mapping (for v2-only and hybrid). */
  v2PieceMap: Map<number, V2PieceRef>
}

export interface ExitTorrentProgress {
  infoHash: string
  infoHashV2?: string
  name?: string
  protocolVersion?: 'v1' | 'v2' | 'hybrid'
  stage: 'connecting-exit' | 'discovering-peers' | 'fetching-metadata' | 'ready' | 'error'
  paused?: boolean
  hasMetadata?: boolean
  message: string
  peersDiscovered: number
  peersConnected: number
  peersUnchoked: number
  verifiedPieces: number
  totalPieces: number
  downloadedBytes: number
  uploadedBytes: number
  totalBytes: number
  downloadSpeed: number
  uploadSpeed: number
  files: ExitTorrentFileEntry[]
  pieceLength?: number
  verifiedPieceIndices?: number[]
  inProgressPieceBytes?: Array<[number, number]>
  error?: string
}

export interface ExitBitTorrentOptions {
  extraTrackers?: readonly string[]
  webSeeds?: readonly string[]
  /** Allow loopback / private RFC1918 peers & trackers (for local interop tests only; default false). */
  allowPrivatePeers?: boolean
  /** Override DHT bootstrap nodes (empty array disables public bootstrap). */
  dhtBootstrapNodes?: readonly [string, number][]
  /** Include built-in public fallback UDP trackers (default true). */
  useFallbackTrackers?: boolean
  /** Direct initial peer endpoints (`ip:port`). */
  initialPeers?: readonly { ip: string; port: number; swarm?: 'v1' | 'v2' }[]
  /** Optional pre-verified raw BEP-9 info bytes hydrated from local cache. */
  initialRawMetadataBytes?: Uint8Array
  /** Optional piece indices already persisted in local cache for this torrent. */
  initialVerifiedPieces?: readonly number[]
  /** Optional async loader for pieces persisted in Hashtree/IndexedDB cache. */
  loadPersistedPiece?: (pieceIndex: number, meta: ExitTorrentMetadata | null) => Promise<Uint8Array | null>
  /** Optional async writer to persist newly verified pieces to Hashtree/IndexedDB cache. */
  persistPiece?: (
    pieceIndex: number,
    data: Uint8Array,
    meta: ExitTorrentMetadata,
    rawInfoBytes: Uint8Array | null,
  ) => Promise<boolean>
  /** Optional hook invoked immediately when torrent metadata resolves (for local persistence). */
  onMetadataReady?: (meta: ExitTorrentMetadata, rawInfoBytes: Uint8Array) => void
  /** Optional hook invoked immediately after a piece passes cryptographic verification (for live partial BEP 52 sharing). */
  onPieceVerified?: (info: {
    meta: ExitTorrentMetadata
    rawInfoBytes: Uint8Array | null
    pieceIndex: number
    data: Uint8Array
  }) => void
}

interface PeerAddr {
  ip: Uint8Array
  port: number
  key: string
  ipStr: string
  swarm: 'v1' | 'v2'
  isSeed: boolean
}

interface PendingBlock {
  piece: number
  begin: number
  length: number
  requestedAt: number
}

function blockKey(piece: number, begin: number): number {
  return piece * 4096 + (begin >>> 14)
}

interface PieceBuffer {
  index: number
  length: number
  data: Uint8Array
  received: Uint8Array
  receivedCount: number
  totalBlocks: number
  requestedBlocks: Array<Map<PeerConnection, number> | undefined>
  blockSources: Array<PeerConnection | undefined>
  owner: PeerConnection | null
  createdAt: number
  lastBlockAt: number
}

interface TrackerState {
  url: string
  nextAnnounceAt: number
  udpConn?: { ip: Uint8Array; port: number; hi: number; lo: number; obtainedAt: number }
}

function asDict(v: BencodeValue | undefined): Record<string, BencodeValue> | null {
  if (!v || typeof v !== 'object' || Array.isArray(v) || v instanceof Uint8Array) return null
  return v
}

function asStr(v: BencodeValue | undefined): string {
  return v instanceof Uint8Array ? TEXT_DEC.decode(v) : ''
}

function asNum(v: BencodeValue | undefined): number {
  return typeof v === 'number' && Number.isFinite(v) ? v : 0
}

function compareUtf8Keys(a: string, b: string): number {
  const ab = TEXT_ENC.encode(a)
  const bb = TEXT_ENC.encode(b)
  const n = Math.min(ab.length, bb.length)
  for (let i = 0; i < n; i++) {
    if (ab[i] !== bb[i]) return ab[i] - bb[i]
  }
  return ab.length - bb.length
}

function base32ToHex(base32: string): string | null {
  const clean = base32.toUpperCase().replace(/=+$/, '')
  let bits = 0
  let value = 0
  const bytes: number[] = []
  for (const ch of clean) {
    const idx = BASE32_ALPHABET.indexOf(ch)
    if (idx < 0) return null
    value = (value << 5) | idx
    bits += 5
    if (bits >= 8) {
      bytes.push((value >>> (bits - 8)) & 0xff)
      bits -= 8
    }
  }
  const hex = bytes.map((b) => b.toString(16).padStart(2, '0')).join('')
  return /^[0-9a-f]{40}$/.test(hex) ? hex : null
}

function parseCompactPeers(
  bytes: Uint8Array,
  swarm: 'v1' | 'v2',
  allowPrivate: boolean,
  flags?: Uint8Array,
): PeerAddr[] {
  const out: PeerAddr[] = []
  const count = Math.floor(bytes.length / 6)
  for (let idx = 0; idx < count; idx++) {
    const i = idx * 6
    const ip = new Uint8Array(bytes.subarray(i, i + 4))
    const port = (bytes[i + 4] << 8) | bytes[i + 5]
    if (port === 0 || !isRoutableIpv4(ip, allowPrivate)) continue
    const ipStr = formatIpv4(ip)
    const key = `${ipKey(ip)}:${port}:${swarm}`
    const isSeed = Boolean(flags && idx < flags.length && (flags[idx] & 0x02) !== 0)
    out.push({ ip, port, key, ipStr, swarm, isSeed })
  }
  return out
}

function parseDictPeers(
  list: readonly BencodeValue[],
  swarm: 'v1' | 'v2',
  allowPrivate: boolean,
): PeerAddr[] {
  const out: PeerAddr[] = []
  for (const item of list) {
    const d = asDict(item)
    if (!d) continue
    const ipStr = asStr(d.ip).trim()
    const port = asNum(d.port)
    const ip = parseIpv4(ipStr)
    if (!ip || port <= 0 || port > 65535 || !isRoutableIpv4(ip, allowPrivate)) continue
    out.push({
      ip,
      port,
      key: `${ipKey(ip)}:${port}:${swarm}`,
      ipStr,
      swarm,
      isSeed: false,
    })
  }
  return out
}

function parseMagnet(
  magnetOrHash: string,
  extraTrackers: readonly string[] = [],
  extraWebSeeds: readonly string[] = [],
  useFallbackTrackers = true,
): {
  infoHashV1: string | null
  infoHashV2: string | null
  trackers: string[]
  webSeeds: string[]
  directPeers: { ip: string; port: number }[]
} {
  const raw = magnetOrHash.trim()
  let infoHashV1: string | null = null
  let infoHashV2: string | null = null
  const trackers = new Set<string>(extraTrackers)
  const webSeeds = new Set<string>(extraWebSeeds)
  const directPeers: { ip: string; port: number }[] = []

  if (/^[0-9a-f]{40}$/i.test(raw)) {
    infoHashV1 = raw.toLowerCase()
  } else if (/^[0-9a-f]{64}$/i.test(raw)) {
    infoHashV2 = raw.toLowerCase()
  } else if (raw.toLowerCase().startsWith('magnet:?')) {
    const params = new URLSearchParams(raw.slice(8))
    for (const xt of params.getAll('xt')) {
      const lower = xt.trim().toLowerCase()
      if (lower.startsWith('urn:btih:')) {
        const h = lower.slice(9)
        if (/^[0-9a-f]{40}$/.test(h)) {
          infoHashV1 = h
        } else if (h.length === 32) {
          const hex = base32ToHex(h)
          if (hex) infoHashV1 = hex
        }
      } else if (lower.startsWith('urn:btmh:1220')) {
        const h = lower.slice(13)
        if (/^[0-9a-f]{64}$/.test(h)) {
          infoHashV2 = h
        }
      }
    }
    for (const tr of params.getAll('tr')) {
      if (tr.trim()) trackers.add(tr.trim())
    }
    for (const ws of params.getAll('ws')) {
      if (ws.trim()) webSeeds.add(ws.trim())
    }
    for (const pe of params.getAll('x.pe')) {
      const m = pe.trim().match(/^(\d{1,3}(?:\.\d{1,3}){3}):(\d{1,5})$/)
      if (m) {
        const port = Number(m[2])
        if (port > 0 && port <= 65535) directPeers.push({ ip: m[1], port })
      }
    }
  }

  if (!infoHashV1 && !infoHashV2) {
    throw new Error('Invalid BitTorrent v1/v2 infoHash or magnet link')
  }
  if (useFallbackTrackers) {
    for (const fb of FALLBACK_UDP_TRACKERS) trackers.add(fb)
  }
  return {
    infoHashV1,
    infoHashV2,
    trackers: [...trackers],
    webSeeds: [...webSeeds],
    directPeers,
  }
}

function urlEncodeRawBytes(bytes: Uint8Array): string {
  let out = ''
  for (const b of bytes) {
    if (
      (b >= 0x30 && b <= 0x39) ||
      (b >= 0x41 && b <= 0x5a) ||
      (b >= 0x61 && b <= 0x7a) ||
      b === 0x2d ||
      b === 0x5f ||
      b === 0x2e ||
      b === 0x7e
    ) {
      out += String.fromCharCode(b)
    } else {
      out += `%${b.toString(16).padStart(2, '0')}`
    }
  }
  return out
}

async function sha1Bytes(data: Uint8Array): Promise<Uint8Array> {
  if (typeof SharedArrayBuffer !== 'undefined' && data.buffer instanceof SharedArrayBuffer) {
    const copy = new Uint8Array(data.byteLength)
    copy.set(data)
    return new Uint8Array(await crypto.subtle.digest('SHA-1', copy))
  }
  return new Uint8Array(await crypto.subtle.digest('SHA-1', data as BufferSource))
}

function bytesEqual(a: Uint8Array, b: Uint8Array, bOffset = 0): boolean {
  if (a.length > b.length - bOffset) return false
  for (let i = 0; i < a.length; i++) {
    if (a[i] !== b[bOffset + i]) return false
  }
  return true
}

function walkV2FileTree(
  tree: Record<string, BencodeValue>,
  prefix: readonly string[],
  out: Array<{ name: string; path: string; length: number; piecesRoot?: Uint8Array }>,
  depth = 0,
): void {
  if (depth > 64) throw new Error('BEP 52 file tree nesting too deep')
  for (const key of Object.keys(tree).sort(compareUtf8Keys)) {
    if (!key) continue
    const node = asDict(tree[key])
    if (!node) continue
    const leaf = asDict(node[''])
    if (leaf && Object.keys(node).length === 1) {
      const attr = asStr(leaf.attr)
      if (attr.includes('l')) continue // symlink has zero payload
      const length = Math.max(0, asNum(leaf.length))
      let piecesRoot: Uint8Array | undefined
      if (length > 0) {
        if (!(leaf['pieces root'] instanceof Uint8Array) || leaf['pieces root'].length !== 32) {
          throw new Error(`Missing BEP 52 pieces root for ${key}`)
        }
        piecesRoot = new Uint8Array(leaf['pieces root'])
      }
      const parts = [...prefix, key]
      out.push({
        name: key,
        path: parts.join('/'),
        length,
        piecesRoot,
      })
    } else {
      walkV2FileTree(node, [...prefix, key], out, depth + 1)
    }
  }
}

export function parseInfoDict(infoBytes: Uint8Array): ExitTorrentMetadata {
  const info = asDict(decodeBencode(infoBytes))
  if (!info) throw new Error('Invalid torrent info dictionary')

  const name = (asStr(info['name.utf-8']) || asStr(info.name)).trim() || 'torrent'
  const pieceLength = asNum(info['piece length'])
  if (!pieceLength || pieceLength < BLOCK_SIZE) {
    throw new Error('Invalid torrent piece length')
  }
  const isPrivate = asNum(info.private) === 1
  const metaVersion = asNum(info['meta version']) || 1
  const fileTree = asDict(info['file tree'])
  const hasV2 = metaVersion >= 2 && Boolean(fileTree)
  const hasV1 = info.pieces instanceof Uint8Array && info.pieces.length > 0

  if (!hasV1 && !hasV2) {
    throw new Error('Torrent info dictionary has neither v1 pieces nor v2 file tree')
  }

  let v1PieceHashes: Uint8Array | null = null
  let v1NumPieces = 0
  if (hasV1) {
    const pieces = info.pieces as Uint8Array
    if (pieces.length % 20 !== 0) throw new Error('Invalid v1 piece hashes length')
    v1PieceHashes = new Uint8Array(pieces)
    v1NumPieces = pieces.length / 20
  }

  const v2Verifiers = new Map<number, FileMerkleVerifier>()
  const v2PieceMap = new Map<number, V2PieceRef>()

  if (hasV2 && fileTree && !hasV1) {
    // Pure BitTorrent v2 (BEP 52): every non-empty file starts on a piece boundary.
    const walked: Array<{ name: string; path: string; length: number; piecesRoot?: Uint8Array }> = []
    walkV2FileTree(fileTree, [], walked)
    const files: ExitTorrentFileEntry[] = []
    const rawSpanFiles: RawSpanFile[] = []
    const isMultiFile = walked.length > 1
    let pieceCursor = 0
    let offset = 0

    for (let idx = 0; idx < walked.length; idx++) {
      const f = walked[idx]
      const fileOffset = pieceCursor * pieceLength
      const entry: ExitTorrentFileEntry = {
        index: idx,
        name: f.name,
        path: f.path,
        length: f.length,
        offset: fileOffset,
        piecesRoot: f.piecesRoot,
      }
      files.push(entry)
      rawSpanFiles.push({ path: f.path, length: f.length, offset: fileOffset, isPad: false })

      if (f.length > 0 && f.piecesRoot) {
        const verifier = new FileMerkleVerifier(f.piecesRoot, f.length, pieceLength)
        v2Verifiers.set(idx, verifier)
        const filePieces = verifier.fileNumPieces
        for (let rp = 0; rp < filePieces; rp++) {
          const pLen = Math.min(pieceLength, f.length - rp * pieceLength)
          v2PieceMap.set(pieceCursor + rp, {
            fileIndex: idx,
            relPiece: rp,
            pieceLength: pLen,
          })
        }
        pieceCursor += filePieces
        const alignedEnd = pieceCursor * pieceLength
        if (isMultiFile && alignedEnd > fileOffset + f.length) {
          rawSpanFiles.push({
            path: '.pad',
            length: alignedEnd - (fileOffset + f.length),
            offset: fileOffset + f.length,
            isPad: true,
          })
          offset = alignedEnd
        } else {
          offset = fileOffset + f.length
        }
      }
    }

    return {
      version: 'v2',
      name,
      isPrivate,
      pieceLength,
      totalLength: offset,
      numPieces: pieceCursor,
      pieceHashes: null,
      files,
      rawSpanFiles,
      v2Verifiers,
      v2PieceMap,
    }
  }

  // v1 or hybrid torrent: parse v1 file list + offsets (preserving pad offsets)
  const files: ExitTorrentFileEntry[] = []
  const rawSpanFiles: RawSpanFile[] = []
  let offset = 0
  if (Array.isArray(info.files)) {
    let idx = 0
    for (const item of info.files) {
      const f = asDict(item)
      if (!f) continue
      const length = Math.max(0, asNum(f.length))
      const rawPath = Array.isArray(f['path.utf-8']) ? f['path.utf-8'] : Array.isArray(f.path) ? f.path : []
      const parts = rawPath.map(asStr).filter(Boolean)
      const attr = asStr(f.attr)
      const isPad = attr.includes('p') || parts[0] === '.pad'
      rawSpanFiles.push({
        path: parts.join('/'),
        length,
        offset,
        isPad,
      })
      if (!isPad && parts.length) {
        files.push({
          index: idx++,
          name: parts[parts.length - 1],
          path: parts.join('/'),
          length,
          offset,
        })
      }
      offset += length
    }
  } else {
    const length = Math.max(0, asNum(info.length))
    files.push({ index: 0, name, path: name, length, offset: 0 })
    rawSpanFiles.push({ path: name, length, offset: 0, isPad: false })
    offset = length
  }

  // For hybrid torrents, also attach v2 piecesRoot & Merkle verifiers for every file.
  if (hasV2 && fileTree) {
    const walked: Array<{ name: string; path: string; length: number; piecesRoot?: Uint8Array }> = []
    walkV2FileTree(fileTree, [], walked)
    const rootByPath = new Map<string, Uint8Array>()
    for (const w of walked) {
      if (w.piecesRoot) rootByPath.set(w.path, w.piecesRoot)
    }
    for (const f of files) {
      const root = rootByPath.get(f.path) ?? (walked.length === 1 ? walked[0].piecesRoot : undefined)
      if (root && f.length > 0 && f.offset % pieceLength === 0) {
        f.piecesRoot = root
        try {
          const verifier = new FileMerkleVerifier(root, f.length, pieceLength)
          v2Verifiers.set(f.index, verifier)
          const firstPiece = Math.floor(f.offset / pieceLength)
          for (let rp = 0; rp < verifier.fileNumPieces; rp++) {
            v2PieceMap.set(firstPiece + rp, {
              fileIndex: f.index,
              relPiece: rp,
              pieceLength: Math.min(pieceLength, f.length - rp * pieceLength),
            })
          }
        } catch {
          /* Fall back cleanly to v1 SHA-1 verification for this file. */
        }
      }
    }
  }

  return {
    version: hasV2 ? 'hybrid' : 'v1',
    name,
    isPrivate,
    pieceLength,
    totalLength: offset,
    numPieces: v1NumPieces,
    pieceHashes: v1PieceHashes,
    files,
    rawSpanFiles,
    v2Verifiers,
    v2PieceMap,
  }
}

class PeerConnection {
  readonly addr: PeerAddr
  readonly sock: TcpSocket
  readonly connectedAt = Date.now()
  readonly handshakeInfoHash: Uint8Array
  private readonly engine: ExitBitTorrentEngine
  private rxData = new Uint8Array(32_768)
  private rxStart = 0
  private rxEnd = 0
  handshakeDone = false
  supportsExt = false
  supportsFast = false
  reservedV2 = false
  protocolV2 = false
  choked = true
  chokedSince = Date.now()
  interested = false
  hasNone = false
  hasAnyPiece = false
  utMetadataId = 0
  utPexId = 0
  metadataSize = 0
  metadataRejected = false
  maxReqQueue = 24
  bitfield = new Set<number>()
  haveAll = false
  allowedFast = new Set<number>()
  pendingBlocks = new Map<number, PendingBlock>()
  rejectedBlocks = new Map<number, number>() // blockKey -> cooldownUntilMs
  snubbed = false
  hashStrikes = 0
  rejectCount = 0
  verifiedPieceCount = 0
  blocksDelivered = 0
  avgBlockMs = 0
  lastTxAt = Date.now()
  lastRxAt = Date.now()
  lastBlockAt = 0
  private bytesRxTotal = 0
  private speedSamples: Array<{ t: number; bytes: number }> = []
  private speedHead = 0
  closed = false
  private closeNotified = false

  constructor(engine: ExitBitTorrentEngine, addr: PeerAddr, sock: TcpSocket) {
    this.engine = engine
    this.addr = addr
    this.sock = sock
    this.handshakeInfoHash =
      addr.swarm === 'v2' && engine.infoHashV2TruncBytes
        ? engine.infoHashV2TruncBytes
        : engine.infoHashBytes

    sock.onData((chunk) => this.onData(chunk))
    sock.onClose(() => this.onClose())
    this.sendHandshake()
  }

  hasPiece(index: number): boolean {
    return this.haveAll || this.bitfield.has(index)
  }

  canRequestPiece(index: number): boolean {
    if (this.closed || !this.handshakeDone || !this.hasPiece(index)) return false
    return !this.choked || this.allowedFast.has(index)
  }

  get totalBytesReceived(): number {
    return this.bytesRxTotal
  }

  recordBlockBytes(len: number, now: number, reqSentAt?: number): void {
    const firstBlock = this.blocksDelivered === 0
    if (firstBlock) {
      const originT = reqSentAt && reqSentAt <= now ? reqSentAt : Math.max(this.connectedAt, now - 50)
      this.speedSamples.push({ t: originT, bytes: 0 })
    }
    this.bytesRxTotal += len
    this.blocksDelivered += 1
    this.lastBlockAt = now
    this.snubbed = false
    if (reqSentAt && reqSentAt <= now) {
      const sampleMs = Math.max(1, now - reqSentAt)
      this.avgBlockMs = this.avgBlockMs === 0 ? sampleMs : this.avgBlockMs * 0.75 + sampleMs * 0.25
    }
    this.speedSamples.push({ t: now, bytes: this.bytesRxTotal })
    while (this.speedHead < this.speedSamples.length && now - this.speedSamples[this.speedHead].t > 4_000) {
      this.speedHead++
    }
    if (this.speedHead > 64) {
      this.speedSamples = this.speedSamples.slice(this.speedHead)
      this.speedHead = 0
    }
  }

  downloadRate(now = Date.now()): number {
    while (this.speedHead < this.speedSamples.length && now - this.speedSamples[this.speedHead].t > 4_000) {
      this.speedHead++
    }
    if (this.speedSamples.length - this.speedHead < 2) return 0
    const oldest = this.speedSamples[this.speedHead]
    const dt = Math.max(0.05, (now - oldest.t) / 1000)
    return Math.max(0, (this.bytesRxTotal - oldest.bytes) / dt)
  }

  desiredQueueDepth(now = Date.now(), cachedRate?: number): number {
    if (this.snubbed) return SNUBBED_REQUESTS_PER_PEER
    const cap = Math.max(4, Math.min(this.maxReqQueue, MAX_REQUESTS_PER_PEER_CAP))
    // Slow-start: probe brand-new peers with 4 blocks; cap unverified peers (0 verified pieces)
    // to 16 blocks (1 typical piece) so a fast malicious peer cannot flood multiple pieces before
    // its first SHA-1/Merkle check bans it.
    if (this.blocksDelivered === 0) return Math.min(INITIAL_PROBE_REQUESTS, cap)
    if (this.verifiedPieceCount === 0) return Math.min(16, cap)
    const rate = cachedRate ?? this.downloadRate(now)
    if (rate <= 0) return Math.min(MIN_REQUESTS_PER_PEER, cap)
    // Match libtorrent's request_queue_time (~1.5s BDP pipeline).
    const target = Math.ceil((rate * 1.5) / BLOCK_SIZE)
    return Math.max(Math.min(MIN_REQUESTS_PER_PEER, cap), Math.min(target, cap))
  }

  private sendRaw(data: Uint8Array): void {
    if (this.closed) return
    this.lastTxAt = Date.now()
    this.engine.recordTxBytes(data.byteLength, this.lastTxAt)
    this.sock.write(data)
  }

  private sendHandshake(): void {
    const hs = new Uint8Array(68)
    hs[0] = 19
    hs.set(PROTOCOL_STR, 1)
    hs[25] = 0x10 // BEP 10 extended messaging
    hs[27] = 0x04 // BEP 6 Fast extension
    if (!this.engine.isPrivateTorrent()) hs[27] |= 0x01 // BEP 5 DHT
    if (this.engine.hasV2Support()) hs[27] |= 0x10 // BEP 52 BitTorrent v2 / hybrid upgrade
    hs.set(this.handshakeInfoHash, 28)
    hs.set(this.engine.peerId, 48)
    this.sendRaw(hs)
  }

  private sendExtHandshake(): void {
    const m: Record<string, BencodeValue> = { ut_metadata: 1 }
    if (!this.engine.isPrivateTorrent()) m.ut_pex = 2
    const dict: Record<string, BencodeValue> = {
      m,
      v: TEXT_ENC.encode('IrisTorrents 1.1'),
      reqq: 250,
    }
    const rawMeta = this.engine.getRawMetadataBytes()
    if (rawMeta) dict.metadata_size = rawMeta.length
    this.sendExtended(0, encodeBencode(dict))
  }

  sendKeepAlive(): void {
    if (this.closed || !this.handshakeDone) return
    this.sendRaw(new Uint8Array(4))
  }

  sendMessage(id: number, payload?: Uint8Array): void {
    if (this.closed) return
    const len = 1 + (payload?.length ?? 0)
    const frame = new Uint8Array(4 + len)
    const dv = new DataView(frame.buffer)
    dv.setUint32(0, len)
    frame[4] = id
    if (payload?.length) frame.set(payload, 5)
    this.sendRaw(frame)
  }

  sendExtended(extId: number, payload: Uint8Array): void {
    const body = new Uint8Array(1 + payload.length)
    body[0] = extId
    body.set(payload, 1)
    this.sendMessage(20, body)
  }

  sendInterested(): void {
    if (this.interested || this.closed || !this.handshakeDone) return
    this.interested = true
    this.sendMessage(2)
  }

  sendNotInterested(): void {
    if (!this.interested || this.closed || !this.handshakeDone) return
    this.interested = false
    this.sendMessage(3)
  }

  requestMetadataPiece(pieceIndex: number): void {
    if (!this.utMetadataId || this.closed || this.metadataRejected) return
    const body = encodeBencode({ msg_type: 0, piece: pieceIndex })
    this.sendExtended(this.utMetadataId, body)
  }

  sendHashRequest(spec: HashRequestSpec): void {
    if (this.closed || !this.protocolV2) return
    const payload = new Uint8Array(48)
    payload.set(spec.fileRoot, 0)
    const dv = new DataView(payload.buffer)
    dv.setUint32(32, spec.base)
    dv.setUint32(36, spec.index)
    dv.setUint32(40, spec.count)
    dv.setUint32(44, spec.proofLayers)
    this.sendMessage(21, payload)
  }

  sendHashReject(fileRoot: Uint8Array, base: number, index: number, count: number, proofLayers: number): void {
    if (this.closed || !this.protocolV2 || fileRoot.length !== 32) return
    const payload = new Uint8Array(48)
    payload.set(fileRoot, 0)
    const dv = new DataView(payload.buffer)
    dv.setUint32(32, base)
    dv.setUint32(36, index)
    dv.setUint32(40, count)
    dv.setUint32(44, proofLayers)
    this.sendMessage(23, payload)
  }

  requestBlock(piece: number, begin: number, length: number): void {
    if (this.closed) return
    const key = blockKey(piece, begin)
    if (this.pendingBlocks.has(key)) return
    this.pendingBlocks.set(key, { piece, begin, length, requestedAt: Date.now() })
    const frame = new Uint8Array(17)
    const dv = new DataView(frame.buffer)
    dv.setUint32(0, 13)
    frame[4] = 6
    dv.setUint32(5, piece)
    dv.setUint32(9, begin)
    dv.setUint32(13, length)
    this.sendRaw(frame)
  }

  cancelBlock(piece: number, begin: number, length: number): void {
    if (this.closed) return
    const key = blockKey(piece, begin)
    if (!this.pendingBlocks.delete(key)) return
    const frame = new Uint8Array(17)
    const dv = new DataView(frame.buffer)
    dv.setUint32(0, 13)
    frame[4] = 8
    dv.setUint32(5, piece)
    dv.setUint32(9, begin)
    dv.setUint32(13, length)
    this.sendRaw(frame)
  }

  private onData(chunk: Uint8Array): void {
    if (this.closed || chunk.length === 0) return
    this.lastRxAt = Date.now()

    if (this.rxStart === this.rxEnd) {
      this.rxStart = 0
      this.rxEnd = 0
    }
    const avail = this.rxEnd - this.rxStart
    if (this.rxEnd + chunk.length > this.rxData.length) {
      const needed = avail + chunk.length
      if (needed <= this.rxData.length) {
        this.rxData.copyWithin(0, this.rxStart, this.rxEnd)
        this.rxStart = 0
        this.rxEnd = avail
      } else {
        let newCap = this.rxData.length
        while (newCap < needed) newCap *= 2
        const grown = new Uint8Array(newCap)
        if (avail > 0) grown.set(this.rxData.subarray(this.rxStart, this.rxEnd), 0)
        this.rxData = grown
        this.rxStart = 0
        this.rxEnd = avail
      }
    }
    this.rxData.set(chunk, this.rxEnd)
    this.rxEnd += chunk.length

    if (!this.handshakeDone) {
      if (this.rxEnd - this.rxStart < 68) return
      const hs = this.rxData.subarray(this.rxStart, this.rxStart + 68)
      if (hs[0] !== 19 || !bytesEqual(PROTOCOL_STR, hs, 1)) {
        this.close()
        return
      }
      const v2Trunc = this.engine.getEffectiveV2TruncBytes()
      const upgradedToV2 = Boolean(v2Trunc && bytesEqual(v2Trunc, hs, 28))
      if (!bytesEqual(this.handshakeInfoHash, hs, 28) && !upgradedToV2) {
        this.close()
        return
      }
      this.supportsExt = (hs[25] & 0x10) !== 0
      this.supportsFast = (hs[27] & 0x04) !== 0
      this.reservedV2 = (hs[27] & 0x10) !== 0
      this.protocolV2 =
        this.addr.swarm === 'v2' ||
        upgradedToV2 ||
        (this.engine.hasV2Support() && this.reservedV2)
      this.rxStart += 68
      this.handshakeDone = true
      if (this.supportsExt) this.sendExtHandshake()
      if (this.supportsFast) this.sendMessage(15) // BEP 6 have_none
      this.engine.onPeerReady(this)
    }

    while (this.rxEnd - this.rxStart >= 4 && !this.closed) {
      const off = this.rxStart
      const msgLen =
        ((this.rxData[off] << 24) |
          (this.rxData[off + 1] << 16) |
          (this.rxData[off + 2] << 8) |
          this.rxData[off + 3]) >>>
        0
      if (msgLen > 512 * 1024) {
        this.close()
        return
      }
      if (this.rxEnd - this.rxStart < 4 + msgLen) break
      const msgId = msgLen > 0 ? this.rxData[off + 4] : -1
      const payload = msgLen > 1 ? this.rxData.subarray(off + 5, off + 4 + msgLen) : EMPTY_BYTES
      this.rxStart = off + 4 + msgLen
      if (msgLen > 0) this.handleMessage(msgId, payload)
    }

    if (this.rxStart === this.rxEnd) {
      this.rxStart = 0
      this.rxEnd = 0
    }
  }

  private handleMessage(id: number, payload: Uint8Array): void {
    switch (id) {
      case 0: // choke
        this.choked = true
        this.chokedSince = Date.now()
        this.engine.releasePeerBlocks(this, true)
        break
      case 1: // unchoke
        this.choked = false
        this.snubbed = false
        this.engine.scheduleWork()
        break
      case 4: // have
        if (payload.length === 4) {
          const idx = new DataView(payload.buffer, payload.byteOffset, 4).getUint32(0)
          this.bitfield.add(idx)
          this.hasAnyPiece = true
          this.hasNone = false
          this.sendInterested()
          this.engine.scheduleWork()
        }
        break
      case 5: // bitfield
        this.bitfield.clear()
        this.haveAll = false
        for (let byteIdx = 0; byteIdx < payload.length; byteIdx++) {
          const b = payload[byteIdx]
          if (b === 0) continue
          for (let bit = 0; bit < 8; bit++) {
            if ((b & (0x80 >> bit)) !== 0) {
              this.bitfield.add(byteIdx * 8 + bit)
            }
          }
        }
        this.hasAnyPiece = this.bitfield.size > 0
        this.hasNone = this.bitfield.size === 0
        if (this.hasAnyPiece) this.sendInterested()
        this.engine.scheduleWork()
        break
      case 7: // piece
        if (payload.length >= 8) {
          const piece =
            ((payload[0] << 24) | (payload[1] << 16) | (payload[2] << 8) | payload[3]) >>> 0
          const begin =
            ((payload[4] << 24) | (payload[5] << 16) | (payload[6] << 8) | payload[7]) >>> 0
          const block = payload.subarray(8)
          const key = blockKey(piece, begin)
          const pending = this.pendingBlocks.get(key)
          this.pendingBlocks.delete(key)
          this.recordBlockBytes(block.length, Date.now(), pending?.requestedAt)
          this.engine.onBlockReceived(this, piece, begin, block)
        }
        break
      case 13: // BEP 6 suggest_piece
        break
      case 14: // BEP 6 have_all
        this.haveAll = true
        this.hasAnyPiece = true
        this.hasNone = false
        this.sendInterested()
        this.engine.scheduleWork()
        break
      case 15: // BEP 6 have_none
        this.haveAll = false
        this.bitfield.clear()
        this.hasAnyPiece = false
        this.hasNone = true
        this.sendNotInterested()
        break
      case 16: // BEP 6 reject_request
        if (payload.length === 12) {
          const piece =
            ((payload[0] << 24) | (payload[1] << 16) | (payload[2] << 8) | payload[3]) >>> 0
          const begin =
            ((payload[4] << 24) | (payload[5] << 16) | (payload[6] << 8) | payload[7]) >>> 0
          this.pendingBlocks.delete(blockKey(piece, begin))
          this.engine.onPeerBlockRejected(this, piece, begin)
        }
        break
      case 17: // BEP 6 allowed_fast
        if (payload.length === 4) {
          const idx = new DataView(payload.buffer, payload.byteOffset, 4).getUint32(0)
          this.allowedFast.add(idx)
          if (this.hasAnyPiece) this.sendInterested()
          this.engine.scheduleWork()
        }
        break
      case 20: // BEP 10 extended
        if (payload.length >= 1) {
          this.handleExtended(payload[0], payload.subarray(1))
        }
        break
      case 21: // BEP 52 hash_request (we don't seed hashes -> reject cleanly)
        if (this.protocolV2 && payload.length === 48) {
          const dv = new DataView(payload.buffer, payload.byteOffset, 48)
          this.sendHashReject(
            payload.subarray(0, 32),
            dv.getUint32(32),
            dv.getUint32(36),
            dv.getUint32(40),
            dv.getUint32(44),
          )
        }
        break
      case 22: // BEP 52 hashes
        if (this.protocolV2 && payload.length >= 48) {
          const dv = new DataView(payload.buffer, payload.byteOffset, 48)
          const fileRoot = payload.subarray(0, 32)
          const base = dv.getUint32(32)
          const index = dv.getUint32(36)
          const count = dv.getUint32(40)
          const proofLayers = dv.getUint32(44)
          const hashesPayload = payload.subarray(48)
          this.engine.onV2Hashes(this, fileRoot, base, index, count, proofLayers, hashesPayload)
        }
        break
      case 23: // BEP 52 hash_reject
        if (this.protocolV2 && payload.length === 48) {
          const dv = new DataView(payload.buffer, payload.byteOffset, 48)
          const fileRoot = payload.subarray(0, 32)
          const base = dv.getUint32(32)
          const index = dv.getUint32(36)
          const count = dv.getUint32(40)
          this.engine.onV2HashReject(this, fileRoot, base, index, count)
        }
        break
    }
  }

  private handleExtended(extId: number, payload: Uint8Array): void {
    try {
      if (extId === 0) {
        const dict = asDict(decodeBencode(payload))
        if (!dict) return
        const m = asDict(dict.m)
        if (m) {
          if (typeof m.ut_metadata === 'number') this.utMetadataId = m.ut_metadata
          if (typeof m.ut_pex === 'number') this.utPexId = m.ut_pex
        }
        const reqq = asNum(dict.reqq)
        if (reqq > 0) {
          this.maxReqQueue = Math.max(4, Math.min(reqq, 250))
        }
        if (
          typeof dict.metadata_size === 'number' &&
          dict.metadata_size > 0 &&
          dict.metadata_size <= MAX_METADATA_SIZE
        ) {
          this.metadataSize = dict.metadata_size
          this.engine.onPeerMetadataAdvertised(this, this.metadataSize)
        }
      } else if (extId === 1) {
        // Our local ut_metadata id is 1
        const { value, next } = decodeBencodePrefix(payload, 0)
        const dict = asDict(value)
        if (!dict) return
        const msgType = asNum(dict.msg_type)
        const piece = asNum(dict.piece)
        if (msgType === 0 && this.utMetadataId > 0) {
          // Peer requested a metadata piece from us
          const rawMeta = this.engine.getRawMetadataBytes()
          const start = piece * METADATA_PIECE_SIZE
          if (rawMeta && piece >= 0 && start < rawMeta.length) {
            const slice = rawMeta.subarray(start, Math.min(rawMeta.length, start + METADATA_PIECE_SIZE))
            const hdr = encodeBencode({ msg_type: 1, piece, total_size: rawMeta.length })
            const reply = new Uint8Array(hdr.length + slice.length)
            reply.set(hdr, 0)
            reply.set(slice, hdr.length)
            this.sendExtended(this.utMetadataId, reply)
          } else {
            this.sendExtended(this.utMetadataId, encodeBencode({ msg_type: 2, piece }))
          }
        } else if (msgType === 1 && next < payload.length) {
          const pieceBytes = payload.subarray(next)
          const totalSize = asNum(dict.total_size) || this.metadataSize
          this.engine.onMetadataPiece(this, piece, totalSize, pieceBytes)
        } else if (msgType === 2) {
          // BEP 9 reject: peer does not have metadata
          this.metadataRejected = true
          this.engine.onMetadataRejected(this, piece)
        }
      } else if (extId === 2) {
        // Our local ut_pex id is 2
        if (this.engine.isPrivateTorrent()) return
        const dict = asDict(decodeBencode(payload))
        if (dict?.added instanceof Uint8Array) {
          const flags = dict['added.f'] instanceof Uint8Array ? dict['added.f'] : undefined
          this.engine.addPeers(
            parseCompactPeers(dict.added, this.addr.swarm, this.engine.allowPrivatePeers, flags),
          )
        }
      }
    } catch {
      /* Ignore malformed peer extended messages. */
    }
  }

  close(): void {
    if (this.closed) return
    this.closed = true
    this.sock.close()
    this.onClose()
  }

  private onClose(): void {
    this.closed = true
    if (this.closeNotified) return
    this.closeNotified = true
    this.engine.onPeerClosed(this)
    this.pendingBlocks.clear()
  }
}

export class ExitBitTorrentEngine {
  readonly infoHash: string
  readonly infoHashBytes: Uint8Array
  readonly infoHashV1: string | null
  readonly infoHashV1Bytes: Uint8Array | null
  readonly infoHashV2: string | null
  readonly infoHashV2Bytes: Uint8Array | null
  readonly infoHashV2TruncBytes: Uint8Array | null
  readonly peerId: Uint8Array
  readonly allowPrivatePeers: boolean

  private readonly net: NetTransport
  private readonly trackerStates: TrackerState[]
  private readonly dhtBootstrapNodes: readonly [string, number][]
  private readonly webSeeds: string[]
  private readonly deadWebSeeds = new Set<string>()
  private readonly webSeedInFlight = new Set<number>()
  private readonly listeners = new Set<(p: ExitTorrentProgress) => void>()

  private stage: ExitTorrentProgress['stage'] = 'discovering-peers'
  private statusMessage = 'Discovering BitTorrent peers…'
  private errorMessage = ''
  private metadata: ExitTorrentMetadata | null = null
  private rawMetadataBytes: Uint8Array | null = null
  private metadataTotalSize = 0
  private metadataPieces = new Map<number, Uint8Array>()
  private metadataPieceSources = new Map<number, PeerConnection>()
  private metadataRequestedAt = new Map<number, { at: number; peer: PeerConnection }>()
  private metadataPeerCursor = 0
  private metadataWaiters: Array<{ resolve: (m: ExitTorrentMetadata) => void; reject: (e: Error) => void }> = []

  private knownPeers = new Map<string, PeerAddr>()
  private triedPeers = new Map<string, number>() // peer.key -> triedAt timestamp
  private bannedIps = new Set<string>()
  private dialingCount = 0
  private peers = new Set<PeerConnection>()

  private verifiedPieces = new Map<number, Uint8Array>()
  private persistedPieces = new Set<number>()
  private loadingPersistedPieces = new Map<number, Promise<Uint8Array | null>>()
  private pinnedEdgePieces = new Set<number>()
  private verifiedBytes = 0
  private inProgress = new Map<number, PieceBuffer>()
  private verifyingPieces = new Set<number>()
  private awaitingV2Hash = new Map<
    number,
    { data: Uint8Array; sources: Set<PeerConnection>; blockSources: Array<PeerConnection | undefined> | null }
  >()
  private pendingHashReqs = new Map<
    string,
    { spec: HashRequestSpec; fileIndex: number; requestedAt: number; peer: PeerConnection }
  >()
  private hashRejectPeers = new Map<string, Set<PeerConnection>>()
  private priorityPieces = new Set<number>()
  private pieceWaiters = new Map<number, Array<{ resolve: (b: Uint8Array) => void; reject: (e: Error) => void }>>()

  private downloadedBytesTotal = 0
  private uploadedBytesTotal = 0
  private discoveredInfoHashV2: string | null = null
  private discoveredInfoHashV2Bytes: Uint8Array | null = null
  private readonly loadPersistedPiece?: ExitBitTorrentOptions['loadPersistedPiece']
  private readonly persistPiece?: ExitBitTorrentOptions['persistPiece']
  private readonly onMetadataReady?: (meta: ExitTorrentMetadata, rawInfoBytes: Uint8Array) => void
  private readonly onPieceVerified?: ExitBitTorrentOptions['onPieceVerified']
  private speedSamples: Array<{ t: number; bytes: number }> = []
  private speedHead = 0
  private uploadSpeedSamples: Array<{ t: number; bytes: number }> = []
  private uploadSpeedHead = 0
  private lastProgressSig = ''
  private smartBanSnapshots = new Map<number, Map<number, { peer: PeerConnection; digest: Uint8Array }>>()
  private pieceAvoidPeers = new Map<number, Set<PeerConnection>>()
  private dhtLookups: KademliaLookup[] = []
  private lastDhtStartAt = 0
  private abortController = new AbortController()
  private schedulerTimer?: ReturnType<typeof setInterval>
  private endgameTimer?: ReturnType<typeof setTimeout>
  private paused = false
  private destroyed = false

  constructor(
    net: NetTransport,
    magnetOrHash: string,
    extraTrackersOrOpts: readonly string[] | ExitBitTorrentOptions = [],
  ) {
    this.net = net
    const opts: ExitBitTorrentOptions = Array.isArray(extraTrackersOrOpts)
      ? { extraTrackers: extraTrackersOrOpts }
      : (extraTrackersOrOpts as ExitBitTorrentOptions)

    this.allowPrivatePeers = Boolean(opts.allowPrivatePeers)
    this.dhtBootstrapNodes = opts.dhtBootstrapNodes ?? DEFAULT_DHT_BOOTSTRAP_NODES
    this.loadPersistedPiece = opts.loadPersistedPiece
    this.persistPiece = opts.persistPiece
    this.onMetadataReady = opts.onMetadataReady
    this.onPieceVerified = opts.onPieceVerified

    const parsed = parseMagnet(
      magnetOrHash,
      opts.extraTrackers ?? [],
      opts.webSeeds ?? [],
      opts.useFallbackTrackers ?? true,
    )
    this.infoHashV1 = parsed.infoHashV1
    this.infoHashV1Bytes = parsed.infoHashV1 ? hexToBytes(parsed.infoHashV1) : null
    this.infoHashV2 = parsed.infoHashV2
    this.infoHashV2Bytes = parsed.infoHashV2 ? hexToBytes(parsed.infoHashV2) : null
    this.infoHashV2TruncBytes = this.infoHashV2Bytes ? this.infoHashV2Bytes.subarray(0, 20) : null
    this.infoHash = parsed.infoHashV1 ?? parsed.infoHashV2!.slice(0, 40)
    this.infoHashBytes = this.infoHashV1Bytes ?? this.infoHashV2TruncBytes!

    this.trackerStates = parsed.trackers.map((url) => ({ url, nextAnnounceAt: 0 }))
    this.webSeeds = parsed.webSeeds.filter((u) => u.startsWith('http://'))

    this.peerId = new Uint8Array(20)
    this.peerId.set(TEXT_ENC.encode('-IR0110-'), 0)
    crypto.getRandomValues(this.peerId.subarray(8))

    const defaultSwarm: 'v1' | 'v2' = this.infoHashV1Bytes ? 'v1' : 'v2'
    const initPeers: PeerAddr[] = []
    for (const p of [...parsed.directPeers, ...(opts.initialPeers ?? [])]) {
      const ip = parseIpv4(p.ip)
      if (!ip || p.port <= 0 || p.port > 65535 || !isRoutableIpv4(ip, this.allowPrivatePeers)) continue
      const swarm: 'v1' | 'v2' =
        'swarm' in p && (p.swarm === 'v1' || p.swarm === 'v2') ? p.swarm : defaultSwarm
      initPeers.push({
        ip,
        port: p.port,
        key: `${ipKey(ip)}:${p.port}:${swarm}`,
        ipStr: formatIpv4(ip),
        swarm,
        isSeed: true,
      })
    }
    if (initPeers.length) this.addPeers(initPeers)
    if (opts.initialRawMetadataBytes?.byteLength) {
      this.hydratePersistedState(opts.initialRawMetadataBytes, opts.initialVerifiedPieces)
    } else if (opts.initialVerifiedPieces?.length) {
      for (const p of opts.initialVerifiedPieces) {
        if (Number.isInteger(p) && p >= 0) this.persistedPieces.add(p)
      }
    }
  }

  /**
   * Hydrate previously verified BEP-9 metadata + cached piece indices (e.g. from IndexedDB)
   * so file lists and cached pieces are available immediately across refreshes.
   */
  hydratePersistedState(rawInfoBytes: Uint8Array, verifiedPieceIndices?: readonly number[]): boolean {
    if (this.destroyed) return false
    let hydratedMeta = false
    if (!this.metadata && rawInfoBytes.byteLength > 0) {
      try {
        const meta = parseInfoDict(rawInfoBytes)
        if (meta.version === 'hybrid' || meta.version === 'v2') {
          const v2Digest = this.infoHashV2Bytes ?? sha256(rawInfoBytes)
          const v2Hex = this.infoHashV2 ?? bytesToHex(v2Digest)
          meta.infoHashV2 = v2Hex
          this.discoveredInfoHashV2 = v2Hex
          this.discoveredInfoHashV2Bytes = v2Digest
        }
        this.metadata = meta
        this.rawMetadataBytes = new Uint8Array(rawInfoBytes)
        this.stage = 'ready'
        this.statusMessage = 'Ready to stream'
        hydratedMeta = true
        for (const w of this.metadataWaiters.splice(0)) w.resolve(meta)
      } catch {
        return false
      }
    }
    if (verifiedPieceIndices?.length) {
      const limit = this.metadata?.numPieces ?? Number.MAX_SAFE_INTEGER
      for (const p of verifiedPieceIndices) {
        if (Number.isInteger(p) && p >= 0 && p < limit) {
          this.persistedPieces.add(p)
        }
      }
    }
    if (hydratedMeta || verifiedPieceIndices?.length) {
      this.emit(true)
    }
    return hydratedMeta
  }

  private hasVerifiedPiece(pieceIndex: number): boolean {
    return this.verifiedPieces.has(pieceIndex) || this.persistedPieces.has(pieceIndex)
  }

  private effectiveRamCacheCapBytes(): number {
    const pieceLen = this.metadata?.pieceLength ?? 0
    if (pieceLen <= 0) return PIECE_CACHE_MAX_BYTES
    return Math.min(PIECE_CACHE_ADAPTIVE_CAP_BYTES, Math.max(PIECE_CACHE_MAX_BYTES, pieceLen * 8))
  }

  private computeTotalCompletedBytes(): number {
    const meta = this.metadata
    if (!meta) return this.downloadedBytesTotal
    const seen = new Set<number>()
    let total = 0
    for (const p of this.verifiedPieces.keys()) {
      seen.add(p)
      total += this.pieceByteLength(p)
    }
    for (const p of this.persistedPieces) {
      if (seen.has(p)) continue
      seen.add(p)
      total += this.pieceByteLength(p)
    }
    for (const [p, pb] of this.inProgress) {
      if (seen.has(p)) continue
      total += Math.min(pb.length, pb.receivedCount * BLOCK_SIZE)
    }
    return Math.min(meta.totalLength, total)
  }

  isPrivateTorrent(): boolean {
    return this.metadata?.isPrivate === true
  }

  getRawMetadataBytes(): Uint8Array | null {
    return this.rawMetadataBytes
  }

  subscribe(handler: (progress: ExitTorrentProgress) => void): () => void {
    this.listeners.add(handler)
    handler(this.getProgress())
    return () => this.listeners.delete(handler)
  }

  recordTxBytes(len: number, now = Date.now()): void {
    if (len <= 0) return
    if (this.uploadSpeedSamples.length === this.uploadSpeedHead) {
      this.uploadSpeedSamples.push({ t: Math.max(0, now - 100), bytes: this.uploadedBytesTotal })
    }
    this.uploadedBytesTotal += len
    this.uploadSpeedSamples.push({ t: now, bytes: this.uploadedBytesTotal })
    while (
      this.uploadSpeedHead < this.uploadSpeedSamples.length &&
      now - this.uploadSpeedSamples[this.uploadSpeedHead].t > 4_000
    ) {
      this.uploadSpeedHead++
    }
    if (this.uploadSpeedHead > 64) {
      this.uploadSpeedSamples = this.uploadSpeedSamples.slice(this.uploadSpeedHead)
      this.uploadSpeedHead = 0
    }
  }

  getProgress(): ExitTorrentProgress {
    const now = Date.now()
    while (this.speedHead < this.speedSamples.length && now - this.speedSamples[this.speedHead].t > 4_000) {
      this.speedHead++
    }
    if (this.speedHead > 64) {
      this.speedSamples = this.speedSamples.slice(this.speedHead)
      this.speedHead = 0
    }
    let downloadSpeed = 0
    const isActivelyDownloading =
      this.inProgress.size > 0 || this.pieceWaiters.size > 0 || this.verifyingPieces.size > 0
    if (isActivelyDownloading && this.speedSamples.length - this.speedHead >= 2) {
      const oldest = this.speedSamples[this.speedHead]
      const dt = Math.max(0.25, (now - oldest.t) / 1000)
      const delta = this.downloadedBytesTotal - oldest.bytes
      downloadSpeed = Math.max(0, Math.round(delta / dt))
    }
    while (
      this.uploadSpeedHead < this.uploadSpeedSamples.length &&
      now - this.uploadSpeedSamples[this.uploadSpeedHead].t > 4_000
    ) {
      this.uploadSpeedHead++
    }
    if (this.uploadSpeedHead > 64) {
      this.uploadSpeedSamples = this.uploadSpeedSamples.slice(this.uploadSpeedHead)
      this.uploadSpeedHead = 0
    }
    let uploadSpeed = 0
    if (this.uploadSpeedSamples.length - this.uploadSpeedHead >= 2) {
      const oldest = this.uploadSpeedSamples[this.uploadSpeedHead]
      const newest = this.uploadSpeedSamples[this.uploadSpeedSamples.length - 1]
      if (now - newest.t <= 4_000) {
        const dt = Math.max(0.25, (now - oldest.t) / 1000)
        const delta = this.uploadedBytesTotal - oldest.bytes
        uploadSpeed = Math.max(0, Math.round(delta / dt))
      }
    }
    let peersUnchoked = 0
    for (const p of this.peers) {
      if (!p.choked) peersUnchoked++
    }
    const effectiveV2 = this.infoHashV2 ?? this.discoveredInfoHashV2
    const verifiedPieceIndices: number[] = []
    if (this.metadata) {
      const seen = new Set<number>()
      for (const p of this.verifiedPieces.keys()) {
        seen.add(p)
        verifiedPieceIndices.push(p)
      }
      for (const p of this.persistedPieces) {
        if (!seen.has(p)) {
          seen.add(p)
          verifiedPieceIndices.push(p)
        }
      }
    }
    const inProgressPieceBytes: Array<[number, number]> = []
    for (const [p, pb] of this.inProgress) {
      if (pb.receivedCount > 0) {
        inProgressPieceBytes.push([p, Math.min(pb.length, pb.receivedCount * BLOCK_SIZE)])
      }
    }
    const completedBytes = this.metadata
      ? this.computeTotalCompletedBytes()
      : this.downloadedBytesTotal
    const totalLength = this.metadata?.totalLength ?? 0
    let displayMessage = this.statusMessage
    if (this.paused) {
      displayMessage = 'Paused'
    } else if (this.stage === 'ready') {
      if (totalLength > 0 && completedBytes >= totalLength) {
        displayMessage = 'Complete'
      } else if (downloadSpeed > 0 || isActivelyDownloading) {
        displayMessage = 'Streaming'
      } else {
        displayMessage = 'Ready to stream'
      }
    }
    return {
      infoHash: this.infoHash,
      ...(effectiveV2 ? { infoHashV2: effectiveV2 } : {}),
      ...(this.metadata?.name ? { name: this.metadata.name } : {}),
      ...(this.metadata ? { protocolVersion: this.metadata.version } : {}),
      stage: this.stage,
      paused: this.paused,
      hasMetadata: Boolean(this.rawMetadataBytes),
      message: displayMessage,
      peersDiscovered: this.knownPeers.size,
      peersConnected: this.peers.size,
      peersUnchoked,
      verifiedPieces: verifiedPieceIndices.length,
      totalPieces: this.metadata?.numPieces ?? 0,
      downloadedBytes: completedBytes,
      uploadedBytes: this.uploadedBytesTotal,
      totalBytes: this.metadata?.totalLength ?? 0,
      downloadSpeed: this.paused ? 0 : downloadSpeed,
      uploadSpeed: this.paused ? 0 : uploadSpeed,
      files: this.metadata?.files ?? [],
      ...(this.metadata ? { pieceLength: this.metadata.pieceLength } : {}),
      ...(verifiedPieceIndices.length > 0 ? { verifiedPieceIndices } : {}),
      ...(inProgressPieceBytes.length > 0 ? { inProgressPieceBytes } : {}),
      error: this.errorMessage || undefined,
    }
  }

  private emit(force = false): void {
    if (this.listeners.size === 0) return
    const snap = this.getProgress()
    const sig = `${snap.stage}|${snap.paused ? 1 : 0}|${snap.hasMetadata ? 1 : 0}|${snap.name ?? ''}|${snap.message}|${snap.peersDiscovered}|${snap.peersConnected}|${snap.peersUnchoked}|${snap.verifiedPieces}|${snap.totalPieces}|${snap.downloadedBytes}|${snap.uploadedBytes}|${snap.downloadSpeed}|${snap.uploadSpeed}|${snap.error ?? ''}`
    if (!force && sig === this.lastProgressSig) return
    this.lastProgressSig = sig
    for (const h of this.listeners) {
      try {
        h(snap)
      } catch {
        /* Isolate listener errors. */
      }
    }
  }

  start(): void {
    if (this.destroyed || this.schedulerTimer) return
    this.emit()
    this.dialMorePeers()
    void this.discoverFromTrackers(false)
    this.startDhtLookups()
    this.schedulerTimer = setInterval(() => {
      if (this.destroyed || this.paused) return
      this.maintainPeers()
      this.dialMorePeers()
      this.requestMissingMetadata()
      this.scheduleWork()
      this.maybeRefreshDiscovery()
      this.emit()
    }, 600)
  }

  isPaused(): boolean {
    return this.paused
  }

  pause(): void {
    if (this.destroyed || this.paused) return
    this.paused = true
    this.emit(true)
  }

  resume(): void {
    if (this.destroyed || !this.paused) return
    this.paused = false
    this.dialMorePeers()
    this.requestMissingMetadata()
    this.scheduleWork()
    this.emit(true)
  }

  reannounce(): void {
    if (this.destroyed) return
    this.paused = false
    this.triedPeers.clear()
    for (const tr of this.trackerStates) tr.nextAnnounceAt = 0
    void this.discoverFromTrackers(false)
    this.startDhtLookups()
    this.dialMorePeers()
    this.requestMissingMetadata()
    this.scheduleWork()
    this.emit(true)
  }

  getMetadata(): ExitTorrentMetadata | null {
    return this.metadata
  }

  hasV2Support(): boolean {
    return (
      this.infoHashV2Bytes !== null ||
      this.discoveredInfoHashV2Bytes !== null ||
      this.metadata?.version === 'v2' ||
      this.metadata?.version === 'hybrid'
    )
  }

  getEffectiveV2TruncBytes(): Uint8Array | null {
    if (this.infoHashV2TruncBytes) return this.infoHashV2TruncBytes
    return this.discoveredInfoHashV2Bytes ? this.discoveredInfoHashV2Bytes.subarray(0, 20) : null
  }

  /**
   * Read boundary sibling bytes `(prefix, suffix)` from the first/last v1 pieces overlapping
   * `fileIndex`, enabling SHA-1 verification of a partial single-file mirror via an `edge_blob`.
   */
  async readV1FileEdgeBytes(
    fileIndex: number,
    signal?: AbortSignal,
  ): Promise<{ prefix: Uint8Array; suffix: Uint8Array }> {
    const meta = await this.waitForMetadata(35_000, signal)
    const file = meta.files[fileIndex]
    if (!file || file.length <= 0 || meta.version === 'v2') {
      return { prefix: new Uint8Array(0), suffix: new Uint8Array(0) }
    }
    const firstPiece = Math.floor(file.offset / meta.pieceLength)
    const prefixLen = file.offset % meta.pieceLength
    let prefix = new Uint8Array(0)
    if (prefixLen > 0) {
      const pBytes = await this.waitForPiece(firstPiece, signal)
      prefix = pBytes.slice(0, prefixLen)
    }
    const fileEnd = file.offset + file.length
    let suffix = new Uint8Array(0)
    if (fileEnd < meta.totalLength && fileEnd % meta.pieceLength !== 0) {
      const lastPiece = Math.floor((fileEnd - 1) / meta.pieceLength)
      const inPieceEnd = fileEnd - lastPiece * meta.pieceLength
      const pBytes = await this.waitForPiece(lastPiece, signal)
      if (inPieceEnd < pBytes.byteLength) {
        suffix = pBytes.slice(inPieceEnd)
      }
    }
    return { prefix, suffix }
  }

  /**
   * Pre-prioritize the first and last pieces of a video container (MP4/MOV `moov` or MKV/WebM
   * `Cues` at EOF) so browsers resolve duration & start playback immediately.
   */
  prioritizeVideoEdges(fileIndex: number): void {
    if (!this.metadata || this.destroyed) return
    const file = this.metadata.files[fileIndex]
    if (!file || file.length <= 0) return
    const pieceLength = this.metadata.pieceLength
    const firstPiece = Math.floor(file.offset / pieceLength)
    const fileEnd = file.offset + file.length
    const lastPiece = Math.floor((fileEnd - 1) / pieceLength)
    const edgePieces = [firstPiece]
    if (lastPiece !== firstPiece) edgePieces.push(lastPiece)
    // Only pre-fetch `lastPiece - 1` when pieces are small (< 4 MiB) or the file's tail in
    // `lastPiece` is tiny (< 512 KiB) so large-piece movies (e.g. 8 MiB MKV) don't waste
    // startup bandwidth on an unnecessary third 8 MiB piece before first frame.
    const bytesInLastPiece = fileEnd - lastPiece * pieceLength
    if (
      lastPiece - 1 > firstPiece &&
      (pieceLength < 4 * 1024 * 1024 || bytesInLastPiece < 512 * 1024)
    ) {
      edgePieces.push(lastPiece - 1)
    }
    this.pinnedEdgePieces.clear()
    for (const p of edgePieces) {
      if (p >= 0 && p < this.metadata.numPieces) {
        this.pinnedEdgePieces.add(p)
        if (!this.hasVerifiedPiece(p)) {
          this.priorityPieces.add(p)
        }
      }
    }
    this.scheduleWork()
  }

  waitForMetadata(timeoutMs = 35_000, signal?: AbortSignal): Promise<ExitTorrentMetadata> {
    if (this.metadata) return Promise.resolve(this.metadata)
    if (this.destroyed) return Promise.reject(new Error('Torrent engine destroyed'))
    this.start()
    return new Promise<ExitTorrentMetadata>((resolve, reject) => {
      const waiter = {
        resolve: (m: ExitTorrentMetadata) => {
          clearTimeout(timer)
          signal?.removeEventListener('abort', onAbort)
          resolve(m)
        },
        reject: (e: Error) => {
          clearTimeout(timer)
          signal?.removeEventListener('abort', onAbort)
          reject(e)
        },
      }
      const onAbort = () => {
        this.metadataWaiters = this.metadataWaiters.filter((w) => w !== waiter)
        waiter.reject(new Error('Metadata fetch aborted'))
      }
      signal?.addEventListener('abort', onAbort, { once: true })
      const timer = setTimeout(() => {
        this.metadataWaiters = this.metadataWaiters.filter((w) => w !== waiter)
        waiter.reject(new Error('Timed out fetching torrent metadata from BitTorrent swarm'))
      }, timeoutMs)
      this.metadataWaiters.push(waiter)
    })
  }

  async readRange(
    fileIndex: number,
    start: number,
    endInclusive: number,
    signal?: AbortSignal,
    options?: { background?: boolean },
  ): Promise<Uint8Array> {
    const meta = await this.waitForMetadata(35_000, signal)
    const file = meta.files[fileIndex]
    if (!file) throw new Error(`Invalid file index ${fileIndex}`)
    if (file.length === 0) return new Uint8Array(0)

    const clampedStart = Math.max(0, Math.min(start, file.length - 1))
    const clampedEnd = Math.max(clampedStart, Math.min(endInclusive, file.length - 1))
    const wantedLen = clampedEnd - clampedStart + 1
    const absStart = file.offset + clampedStart
    const absEnd = file.offset + clampedEnd

    const firstPiece = Math.floor(absStart / meta.pieceLength)
    const lastPiece = Math.floor(absEnd / meta.pieceLength)

    if (!options?.background) {
      // Prioritize requested pieces + byte-budgeted sequential lookahead for smooth playback.
      // Preserve pinned video edge pieces (head/tail) while dropping stale non-waited lookahead
      // so seeks (e.g. MP4 moov / MKV Cues at EOF) get immediate bandwidth.
      for (const old of [...this.priorityPieces]) {
        if (!this.pieceWaiters.has(old) && !this.pinnedEdgePieces.has(old)) {
          this.priorityPieces.delete(old)
        }
      }
      const lookaheadCount = Math.max(
        1,
        Math.min(STREAM_LOOKAHEAD_PIECES, Math.ceil(STREAM_LOOKAHEAD_BYTES / meta.pieceLength)),
      )
      const fileLastPiece = Math.floor((file.offset + file.length - 1) / meta.pieceLength)
      const lookaheadEnd = Math.min(meta.numPieces - 1, fileLastPiece, lastPiece + lookaheadCount)
      for (let p = firstPiece; p <= lookaheadEnd; p++) {
        if (!this.hasVerifiedPiece(p)) this.priorityPieces.add(p)
      }
      this.scheduleWork()
    }

    const out = new Uint8Array(wantedLen)
    let outPos = 0
    for (let p = firstPiece; p <= lastPiece; p++) {
      const pieceBytes = await this.waitForPiece(p, signal)
      const pieceAbsStart = p * meta.pieceLength
      const sliceStart = Math.max(0, absStart - pieceAbsStart)
      const sliceEnd = Math.min(pieceBytes.length, absEnd - pieceAbsStart + 1)
      const part = pieceBytes.subarray(sliceStart, sliceEnd)
      out.set(part, outPos)
      outPos += part.length
    }
    return out
  }

  async downloadFile(fileIndex: number, signal?: AbortSignal): Promise<Uint8Array> {
    const meta = await this.waitForMetadata(35_000, signal)
    const file = meta.files[fileIndex]
    if (!file) throw new Error(`Invalid file index ${fileIndex}`)
    if (file.length === 0) return new Uint8Array(0)
    return this.readRange(fileIndex, 0, file.length - 1, signal)
  }

  private waitForPiece(pieceIndex: number, signal?: AbortSignal): Promise<Uint8Array> {
    const cached = this.verifiedPieces.get(pieceIndex)
    if (cached) {
      // Touch LRU order so active playback pieces are never evicted prematurely.
      this.verifiedPieces.delete(pieceIndex)
      this.verifiedPieces.set(pieceIndex, cached)
      return Promise.resolve(cached)
    }
    if (this.destroyed) return Promise.reject(new Error('Torrent engine destroyed'))

    // If this piece was persisted locally in IndexedDB, load it straight from disk with 0 exit traffic.
    if (this.persistedPieces.has(pieceIndex) && this.loadPersistedPiece) {
      let loader = this.loadingPersistedPieces.get(pieceIndex)
      if (!loader) {
        loader = this.loadPersistedPiece(pieceIndex, this.metadata)
          .catch(() => null)
          .finally(() => {
            this.loadingPersistedPieces.delete(pieceIndex)
          })
        this.loadingPersistedPieces.set(pieceIndex, loader)
      }
      return loader.then((diskBytes) => {
        if (this.destroyed) throw new Error('Torrent engine destroyed')
        if (signal?.aborted) throw new Error('Piece read aborted')
        const expectedLen = this.pieceByteLength(pieceIndex)
        if (diskBytes && (expectedLen === 0 || diskBytes.byteLength === expectedLen)) {
          this.storeVerifiedPiece(pieceIndex, diskBytes)
          return diskBytes
        }
        // Cache entry was evicted or missing on disk -> download from swarm transparently.
        this.persistedPieces.delete(pieceIndex)
        return this.waitForNetworkPiece(pieceIndex, signal)
      })
    }

    return this.waitForNetworkPiece(pieceIndex, signal)
  }

  private waitForNetworkPiece(pieceIndex: number, signal?: AbortSignal): Promise<Uint8Array> {
    const cached = this.verifiedPieces.get(pieceIndex)
    if (cached) return Promise.resolve(cached)
    if (this.destroyed) return Promise.reject(new Error('Torrent engine destroyed'))

    this.priorityPieces.add(pieceIndex)

    return new Promise<Uint8Array>((resolve, reject) => {
      const list = this.pieceWaiters.get(pieceIndex) ?? []
      const waiter = {
        resolve: (b: Uint8Array) => {
          signal?.removeEventListener('abort', onAbort)
          resolve(b)
        },
        reject: (e: Error) => {
          signal?.removeEventListener('abort', onAbort)
          reject(e)
        },
      }
      const onAbort = () => {
        const arr = this.pieceWaiters.get(pieceIndex)
        if (arr) {
          const next = arr.filter((w) => w !== waiter)
          if (next.length) this.pieceWaiters.set(pieceIndex, next)
          else this.pieceWaiters.delete(pieceIndex)
        }
        waiter.reject(new Error('Piece read aborted'))
      }
      signal?.addEventListener('abort', onAbort, { once: true })
      list.push(waiter)
      this.pieceWaiters.set(pieceIndex, list)
      this.scheduleWork()
    })
  }

  addPeers(addrs: readonly PeerAddr[]): void {
    if (this.destroyed) return
    let added = false
    for (const a of addrs) {
      if (this.bannedIps.has(a.ipStr)) continue
      const existing = this.knownPeers.get(a.key)
      if (!existing) {
        this.knownPeers.set(a.key, a)
        added = true
      } else if (a.isSeed && !existing.isSeed) {
        existing.isSeed = true
      }
    }
    if (added) {
      if (this.stage === 'discovering-peers') {
        this.statusMessage = `Found ${this.knownPeers.size} peers — connecting…`
      }
      this.dialMorePeers()
      this.emit()
    }
  }

  private countUntriedPeers(now = Date.now()): number {
    let n = 0
    for (const addr of this.knownPeers.values()) {
      if (this.bannedIps.has(addr.ipStr)) continue
      const triedAt = this.triedPeers.get(addr.key)
      if (!triedAt || now - triedAt >= 30_000) n++
    }
    return n
  }

  private maintainPeers(): void {
    const now = Date.now()
    const hasFreshCandidates = this.countUntriedPeers(now) > 0

    for (const peer of [...this.peers]) {
      if (peer.closed) {
        this.peers.delete(peer)
        continue
      }
      // 1) Evict stalled handshakes
      if (!peer.handshakeDone && now - peer.connectedAt > HANDSHAKE_TIMEOUT_MS) {
        peer.close()
        continue
      }
      // 2) Send periodic keep-alive on idle connections
      if (peer.handshakeDone && now - peer.lastTxAt >= KEEPALIVE_INTERVAL_MS) {
        peer.sendKeepAlive()
      }
      // 3) Detect snubbed peers (unproven silent peers fast at 1.2s; proven peers at 10s)
      if (peer.pendingBlocks.size > 0) {
        let oldestReq = now
        for (const req of peer.pendingBlocks.values()) {
          if (req.requestedAt < oldestReq) oldestReq = req.requestedAt
        }
        const snubAfter = peer.blocksDelivered === 0 ? UNPROVEN_SNUB_MS : SNUB_TIMEOUT_MS
        if (now - oldestReq >= snubAfter && now - peer.lastBlockAt >= snubAfter) {
          peer.snubbed = true
          if (peer.blocksDelivered === 0) {
            this.releasePeerBlocks(peer, false)
          }
        }
      }
      // 4) Rotate out useless/choked/snubbed peers when fresher candidates exist
      if (this.metadata && hasFreshCandidates) {
        const uselessEmpty = peer.hasNone && now - peer.connectedAt > 4_000
        const stuckChoked =
          peer.choked && peer.allowedFast.size === 0 && now - peer.chokedSince > CHOKED_EVICT_MS
        const deadSnubbed =
          peer.snubbed && peer.lastBlockAt > 0 && now - peer.lastBlockAt > 15_000 && this.peers.size >= 4
        if (uselessEmpty || stuckChoked || deadSnubbed) {
          peer.close()
        }
      }
    }
  }

  private dialMorePeers(): void {
    if (this.destroyed || this.paused) return
    const now = Date.now()
    const connectedKeys = new Set<string>()
    for (const p of this.peers) connectedKeys.add(p.addr.key)

    // Prioritize known seeds (from PEX `added.f & 0x02` or direct peer hints) first, then untried peers.
    const candidates = [...this.knownPeers.values()]
      .filter((addr) => {
        if (this.bannedIps.has(addr.ipStr)) return false
        if (connectedKeys.has(addr.key)) return false
        const triedAt = this.triedPeers.get(addr.key)
        // Re-allow dialing previously failed/evicted peers after 30s if we are low on peers.
        if (triedAt && now - triedAt < 30_000) return false
        return true
      })
      .sort((a, b) => Number(b.isSeed) - Number(a.isSeed))

    for (const addr of candidates) {
      if (this.peers.size + this.dialingCount >= MAX_PEERS_DIALING) break
      if (this.peers.size >= MAX_PEERS_CONNECTED) break
      this.triedPeers.set(addr.key, now)
      this.dialingCount++
      void this.net
        .connectTcp(addr.ip, addr.port, 5_500, this.abortController.signal)
        .then((sock) => {
          this.dialingCount--
          if (this.destroyed || this.peers.size >= MAX_PEERS_CONNECTED || this.bannedIps.has(addr.ipStr)) {
            sock.close()
            return
          }
          const conn = new PeerConnection(this, addr, sock)
          this.peers.add(conn)
          if (this.stage === 'discovering-peers') {
            this.stage = 'fetching-metadata'
            this.statusMessage = `Connected to ${this.peers.size} peer${this.peers.size === 1 ? '' : 's'} — fetching metadata…`
          }
          this.emit()
        })
        .catch(() => {
          this.dialingCount--
        })
    }
  }

  onPeerReady(peer: PeerConnection): void {
    if (this.stage === 'discovering-peers') {
      this.stage = 'fetching-metadata'
      this.statusMessage = `Connected to ${this.peers.size} peers — fetching metadata…`
    }
    // If peer didn't support BEP 6 / hasn't sent bitfield yet, request metadata once ext handshake arrives.
    if (this.metadata && peer.hasAnyPiece) peer.sendInterested()
    this.scheduleWork()
    this.emit()
  }

  onPeerClosed(peer: PeerConnection): void {
    this.peers.delete(peer)
    this.releasePeerBlocks(peer, false)

    // Immediately release any metadata or v2 hash requests assigned to this peer
    for (const [idx, req] of [...this.metadataRequestedAt.entries()]) {
      if (req.peer === peer) this.metadataRequestedAt.delete(idx)
    }
    for (const [k, req] of [...this.pendingHashReqs.entries()]) {
      if (req.peer === peer) this.pendingHashReqs.delete(k)
    }

    if (!this.destroyed) {
      this.dialMorePeers()
      this.requestMissingMetadata()
      this.scheduleWork()
      this.emit()
    }
  }

  releasePeerBlocks(peer: PeerConnection, keepAllowedFast: boolean): void {
    let released = false
    for (const [k, req] of [...peer.pendingBlocks.entries()]) {
      if (keepAllowedFast && peer.allowedFast.has(req.piece)) continue
      peer.pendingBlocks.delete(k)
      const pb = this.inProgress.get(req.piece)
      if (pb) {
        const blockIdx = req.begin >>> 14
        pb.requestedBlocks[blockIdx]?.delete(peer)
        if (pb.owner === peer) pb.owner = null
      }
      released = true
    }
    if (released && !this.destroyed) {
      this.scheduleWork()
    }
  }

  onPeerBlockRejected(peer: PeerConnection, piece: number, begin: number): void {
    const now = Date.now()
    peer.rejectedBlocks.set(blockKey(piece, begin), now + 8_000)
    peer.rejectCount += 1
    const pb = this.inProgress.get(piece)
    if (pb) {
      const blockIdx = begin >>> 14
      pb.requestedBlocks[blockIdx]?.delete(peer)
      if (pb.owner === peer) pb.owner = null
    }
    // Evict reject-spammers that advertise pieces but refuse every request
    if (peer.rejectCount >= 8 && peer.totalBytesReceived === 0) {
      this.banPeer(peer)
      return
    }
    if (!this.destroyed) this.scheduleWork()
  }

  private banPeer(peer: PeerConnection): void {
    this.bannedIps.add(peer.addr.ipStr)
    peer.close()
  }

  private penalizePeers(sources: Iterable<PeerConnection>, immediateBanIfSingle: boolean): void {
    const unique = [...new Set(sources)].filter((p) => !p.closed || !this.bannedIps.has(p.addr.ipStr))
    if (unique.length === 1 && immediateBanIfSingle) {
      this.banPeer(unique[0])
      return
    }
    for (const p of unique) {
      p.hashStrikes++
      if (p.hashStrikes >= 2) {
        this.banPeer(p)
      }
    }
  }

  onPeerMetadataAdvertised(peer: PeerConnection, totalSize: number): void {
    if (this.metadata || this.destroyed) return
    if (!this.metadataTotalSize) this.metadataTotalSize = totalSize
    this.stage = 'fetching-metadata'
    this.statusMessage = `Fetching metadata (${Math.ceil(totalSize / 1024)} KB)…`
    this.requestMissingMetadata(peer)
    this.emit()
  }

  onMetadataRejected(peer: PeerConnection, pieceIndex: number): void {
    const req = this.metadataRequestedAt.get(pieceIndex)
    if (req?.peer === peer) this.metadataRequestedAt.delete(pieceIndex)
    if (!this.metadata && !this.destroyed) this.requestMissingMetadata()
  }

  private requestMissingMetadata(preferredPeer?: PeerConnection): void {
    if (this.metadata || !this.metadataTotalSize || this.destroyed) return
    const totalPieces = Math.ceil(this.metadataTotalSize / METADATA_PIECE_SIZE)
    const now = Date.now()
    const peers = preferredPeer
      ? [preferredPeer, ...[...this.peers].filter((p) => p !== preferredPeer)]
      : [...this.peers]
    const readyPeers = peers.filter(
      (p) =>
        !p.closed &&
        p.utMetadataId > 0 &&
        !p.metadataRejected &&
        (p.metadataSize === 0 || p.metadataSize === this.metadataTotalSize),
    )
    if (!readyPeers.length) return
    const withMeta = readyPeers.filter((p) => p.metadataSize === this.metadataTotalSize)
    const pool = withMeta.length > 0 ? withMeta : readyPeers

    for (let i = 0; i < totalPieces; i++) {
      if (this.metadataPieces.has(i)) continue
      const last = this.metadataRequestedAt.get(i)
      if (last && !last.peer.closed && now - last.at < 2500) continue
      // Rotate peers on retry so a silent peer never starves metadata download
      let chosen = pool[this.metadataPeerCursor % pool.length]
      this.metadataPeerCursor = (this.metadataPeerCursor + 1) % pool.length
      if (last && chosen === last.peer && pool.length > 1) {
        chosen = pool[this.metadataPeerCursor % pool.length]
        this.metadataPeerCursor = (this.metadataPeerCursor + 1) % pool.length
      }
      this.metadataRequestedAt.set(i, { at: now, peer: chosen })
      chosen.requestMetadataPiece(i)
    }
  }

  onMetadataPiece(peer: PeerConnection, pieceIndex: number, totalSize: number, bytes: Uint8Array): void {
    if (this.metadata || this.destroyed) return
    if (totalSize <= 0 || totalSize > MAX_METADATA_SIZE) return
    if (!this.metadataTotalSize) this.metadataTotalSize = totalSize
    if (totalSize !== this.metadataTotalSize) return
    const totalPieces = Math.ceil(this.metadataTotalSize / METADATA_PIECE_SIZE)
    if (pieceIndex < 0 || pieceIndex >= totalPieces) return
    const expectedPieceLen =
      pieceIndex === totalPieces - 1
        ? this.metadataTotalSize - pieceIndex * METADATA_PIECE_SIZE
        : METADATA_PIECE_SIZE
    if (bytes.length !== expectedPieceLen) return

    if (!this.metadataPieces.has(pieceIndex)) {
      this.metadataPieces.set(pieceIndex, new Uint8Array(bytes))
      this.metadataPieceSources.set(pieceIndex, peer)
    }
    if (this.metadataPieces.size < totalPieces) return

    const full = new Uint8Array(this.metadataTotalSize)
    let offset = 0
    for (let i = 0; i < totalPieces; i++) {
      const part = this.metadataPieces.get(i)
      if (!part) return
      full.set(part, offset)
      offset += part.length
    }
    if (offset !== this.metadataTotalSize) return

    const contributors = [...this.metadataPieceSources.values()]

    void (async () => {
      if (this.metadata || this.destroyed) return
      let valid = true
      if (this.infoHashV2Bytes) {
        const digest256 = sha256(full)
        if (!hashesEqual32(digest256, this.infoHashV2Bytes)) valid = false
      }
      if (valid && this.infoHashV1Bytes) {
        const digest1 = await sha1Bytes(full)
        if (!bytesEqual(digest1, this.infoHashV1Bytes)) valid = false
      }
      if (this.metadata || this.destroyed) return
      if (!valid) {
        // Corrupt metadata from bad peer(s): penalize/ban and reset so clean peers can serve it.
        this.penalizePeers(contributors, true)
        this.metadataPieces.clear()
        this.metadataPieceSources.clear()
        this.metadataRequestedAt.clear()
        this.metadataTotalSize = 0
        for (const p of this.peers) {
          if (!p.closed && p.metadataSize > 0 && !p.metadataRejected) {
            this.metadataTotalSize = p.metadataSize
            break
          }
        }
        this.requestMissingMetadata()
        return
      }
      try {
        const meta = parseInfoDict(full)
        if (meta.version === 'hybrid' || meta.version === 'v2') {
          const v2Digest = this.infoHashV2Bytes ?? sha256(full)
          const v2Hex = this.infoHashV2 ?? bytesToHex(v2Digest)
          meta.infoHashV2 = v2Hex
          this.discoveredInfoHashV2 = v2Hex
          this.discoveredInfoHashV2Bytes = v2Digest
          for (const p of this.peers) {
            if (!p.closed && p.handshakeDone && p.reservedV2) {
              p.protocolV2 = true
            }
          }
        }
        this.metadata = meta
        this.rawMetadataBytes = full
        if (this.onMetadataReady) {
          try {
            this.onMetadataReady(meta, full)
          } catch {
            /* Optional persistence hook. */
          }
        }
        if (meta.isPrivate) {
          // BEP 27: strictly disable DHT for private torrents.
          for (const d of this.dhtLookups) d.stop()
          this.dhtLookups = []
        }
        this.stage = 'ready'
        this.statusMessage = 'Ready to stream'
        this.emit()
        for (const w of this.metadataWaiters.splice(0)) w.resolve(meta)
        this.scheduleWork()
      } catch (err) {
        this.penalizePeers(contributors, true)
        this.metadataPieces.clear()
        this.metadataPieceSources.clear()
        this.metadataRequestedAt.clear()
        this.metadataTotalSize = 0
        this.errorMessage = err instanceof Error ? err.message : String(err)
        this.emit()
      }
    })()
  }

  private v1PieceByteLength(index: number): number {
    if (!this.metadata) return 0
    const start = index * this.metadata.pieceLength
    return Math.max(0, Math.min(this.metadata.pieceLength, this.metadata.totalLength - start))
  }

  private pieceByteLength(index: number): number {
    if (!this.metadata) return 0
    if (this.metadata.version === 'v2' || this.metadata.version === 'hybrid') {
      const v2Len = this.metadata.v2PieceMap.get(index)?.pieceLength
      if (v2Len !== undefined) return v2Len
      if (this.metadata.version === 'v2') return 0
    }
    return this.v1PieceByteLength(index)
  }

  private getOrCreatePieceBuffer(index: number): PieceBuffer {
    let pb = this.inProgress.get(index)
    if (!pb) {
      const now = Date.now()
      const length = this.pieceByteLength(index)
      const totalBlocks = Math.ceil(length / BLOCK_SIZE)
      pb = {
        index,
        length,
        data: new Uint8Array(length),
        received: new Uint8Array(totalBlocks),
        receivedCount: 0,
        totalBlocks,
        requestedBlocks: new Array<Map<PeerConnection, number> | undefined>(totalBlocks),
        blockSources: new Array<PeerConnection | undefined>(totalBlocks),
        owner: null,
        createdAt: now,
        lastBlockAt: now,
      }
      this.inProgress.set(index, pb)
    }
    return pb
  }

  private hasAvailableV2HashPeer(pieceIndex: number): boolean {
    const meta = this.metadata
    if (!meta) return false
    const ref = meta.v2PieceMap.get(pieceIndex)
    const verifier = ref ? meta.v2Verifiers.get(ref.fileIndex) : undefined
    const spec = ref && verifier ? verifier.buildPieceHashRequest(ref.relPiece) : null
    const reqKey = ref && spec ? `${ref.fileIndex}:${spec.base}:${spec.index}:${spec.count}` : ''
    const rejected = reqKey ? this.hashRejectPeers.get(reqKey) : undefined
    for (const p of this.peers) {
      if (!p.closed && p.handshakeDone && p.protocolV2 && !rejected?.has(p)) {
        return true
      }
    }
    return false
  }

  private ensureV2PieceHash(pieceIndex: number, now: number): void {
    const meta = this.metadata
    if (!meta || (meta.version !== 'v2' && meta.version !== 'hybrid')) return
    const ref = meta.v2PieceMap.get(pieceIndex)
    if (!ref) return
    const verifier = meta.v2Verifiers.get(ref.fileIndex)
    if (!verifier || verifier.hasPieceHash(ref.relPiece)) return
    const spec = verifier.buildPieceHashRequest(ref.relPiece)
    if (!spec) return

    const reqKey = `${ref.fileIndex}:${spec.base}:${spec.index}:${spec.count}`
    const existing = this.pendingHashReqs.get(reqKey)
    if (existing && !existing.peer.closed && now - existing.requestedAt < HASH_REQUEST_RETRY_MS) {
      return
    }

    const rejected = this.hashRejectPeers.get(reqKey)
    const v2Peers = [...this.peers].filter(
      (p) => !p.closed && p.handshakeDone && p.protocolV2 && !rejected?.has(p),
    )
    if (!v2Peers.length) return
    // Prefer a v2 peer that actually advertises this piece
    const chosen = v2Peers.find((p) => p.hasPiece(pieceIndex)) ?? v2Peers[0]
    this.pendingHashReqs.set(reqKey, { spec, fileIndex: ref.fileIndex, requestedAt: now, peer: chosen })
    chosen.sendHashRequest(spec)
  }

  onV2Hashes(
    peer: PeerConnection,
    fileRoot: Uint8Array,
    base: number,
    index: number,
    count: number,
    proofLayers: number,
    hashesPayload: Uint8Array,
  ): void {
    const meta = this.metadata
    if (!meta || this.destroyed) return

    let matchedFileIndex = -1
    let matchedVerifier: FileMerkleVerifier | null = null
    for (const [fIdx, verifier] of meta.v2Verifiers.entries()) {
      if (hashesEqual32(verifier.piecesRoot, fileRoot)) {
        matchedFileIndex = fIdx
        matchedVerifier = verifier
        break
      }
    }
    if (!matchedVerifier || matchedFileIndex < 0) return

    const reqKey = `${matchedFileIndex}:${base}:${index}:${count}`
    this.pendingHashReqs.delete(reqKey)
    this.hashRejectPeers.delete(reqKey)

    const ok = matchedVerifier.addHashesResponse(base, index, count, proofLayers, hashesPayload)
    if (!ok) {
      // Peer sent forged or malformed Merkle proof -> ban immediately!
      this.banPeer(peer)
      this.scheduleWork()
      return
    }

    // Verify any already-downloaded pieces waiting for this file's piece hashes.
    for (const [pieceIdx, pending] of [...this.awaitingV2Hash.entries()]) {
      const ref = meta.v2PieceMap.get(pieceIdx)
      if (!ref || ref.fileIndex !== matchedFileIndex) continue
      if (matchedVerifier.hasPieceHash(ref.relPiece)) {
        this.awaitingV2Hash.delete(pieceIdx)
        void this.verifyAndCompletePiece(pieceIdx, pending.data, pending.sources, pending.blockSources)
      }
    }
    this.scheduleWork()
  }

  onV2HashReject(
    peer: PeerConnection,
    fileRoot: Uint8Array,
    base: number,
    index: number,
    count: number,
  ): void {
    const meta = this.metadata
    if (!meta || this.destroyed) return
    for (const [fIdx, verifier] of meta.v2Verifiers.entries()) {
      if (!hashesEqual32(verifier.piecesRoot, fileRoot)) continue
      const reqKey = `${fIdx}:${base}:${index}:${count}`
      const cur = this.pendingHashReqs.get(reqKey)
      if (cur?.peer === peer) this.pendingHashReqs.delete(reqKey)
      let set = this.hashRejectPeers.get(reqKey)
      if (!set) {
        set = new Set()
        this.hashRejectPeers.set(reqKey, set)
      }
      set.add(peer)
      break
    }
    this.scheduleWork()
  }

  scheduleWork(): void {
    if (!this.metadata || this.destroyed || this.paused) return
    const now = Date.now()

    // Collect ordered candidate pieces: actively awaited pieces first, then pinned video edges,
    // then bounded sequential lookahead pieces.
    const candidates: number[] = []
    const seen = new Set<number>()
    let maxCandidatePiece = -1
    const canSchedule = (p: number): boolean =>
      p >= 0 &&
      p < this.metadata!.numPieces &&
      !this.hasVerifiedPiece(p) &&
      !this.verifyingPieces.has(p) &&
      !this.awaitingV2Hash.has(p)

    for (const p of this.pieceWaiters.keys()) {
      if (canSchedule(p)) {
        candidates.push(p)
        seen.add(p)
        if (p > maxCandidatePiece) maxCandidatePiece = p
      }
    }
    for (const p of this.pinnedEdgePieces) {
      if (!seen.has(p) && canSchedule(p)) {
        candidates.push(p)
        seen.add(p)
      }
    }
    for (const p of this.priorityPieces) {
      if (!seen.has(p) && canSchedule(p)) {
        candidates.push(p)
        seen.add(p)
        if (p > maxCandidatePiece) maxCandidatePiece = p
      }
    }
    // Also keep requesting missing BEP 52 piece hashes for v2 and hybrid torrents.
    if (this.metadata.version === 'v2' || this.metadata.version === 'hybrid') {
      for (const p of [...this.awaitingV2Hash.keys()]) {
        if (this.metadata.version === 'hybrid' && !this.hasAvailableV2HashPeer(p)) {
          const pending = this.awaitingV2Hash.get(p)
          if (pending) {
            this.awaitingV2Hash.delete(p)
            void this.verifyAndCompletePiece(p, pending.data, pending.sources, pending.blockSources)
          }
        } else {
          this.ensureV2PieceHash(p, now)
        }
      }
      for (const p of candidates) this.ensureV2PieceHash(p, now)
    }

    if (!candidates.length) return

    // Compute per-peer rates ONCE and sort active peers fastest-first (proven > unproven > snubbed).
    const activePeers: Array<{ peer: PeerConnection; rate: number }> = []
    let fastestRate = 0
    for (const p of this.peers) {
      if (p.closed || !p.handshakeDone || (p.choked && p.allowedFast.size === 0)) continue
      // Expire stale pending requests & early-snub silent unproven peers
      let oldestPendingAt = now
      for (const [k, req] of p.pendingBlocks) {
        const age = now - req.requestedAt
        if (age > 8_000) {
          p.pendingBlocks.delete(k)
          const pb = this.inProgress.get(req.piece)
          if (pb) {
            pb.requestedBlocks[req.begin >>> 14]?.delete(p)
            if (pb.owner === p) pb.owner = null
          }
        } else if (req.requestedAt < oldestPendingAt) {
          oldestPendingAt = req.requestedAt
        }
      }
      if (p.pendingBlocks.size > 0 && p.blocksDelivered === 0 && now - oldestPendingAt >= UNPROVEN_SNUB_MS) {
        p.snubbed = true
        for (const [k, req] of p.pendingBlocks) {
          p.pendingBlocks.delete(k)
          const pb = this.inProgress.get(req.piece)
          if (pb) {
            pb.requestedBlocks[req.begin >>> 14]?.delete(p)
            if (pb.owner === p) pb.owner = null
          }
        }
      }
      const rate = p.downloadRate(now)
      if (!p.snubbed && rate > fastestRate) fastestRate = rate
      activePeers.push({ peer: p, rate })
    }
    if (activePeers.length > 0) {
      activePeers.sort((a, b) => {
        if (a.peer.snubbed !== b.peer.snubbed) return a.peer.snubbed ? 1 : -1
        if (b.rate !== a.rate) return b.rate - a.rate
        if (b.peer.verifiedPieceCount !== a.peer.verifiedPieceCount) {
          return b.peer.verifiedPieceCount - a.peer.verifiedPieceCount
        }
        return a.peer.rejectCount - b.peer.rejectCount
      })

      // Byte-budgeted lookahead cap so huge-piece torrents (e.g. 8 MiB MKV) concentrate
      // swarm bandwidth on awaited + edge pieces instead of spreading across 64 MiB at once.
      const maxProbeByBytes = Math.max(
        2,
        Math.min(MAX_PROBE_LOOKAHEAD_PIECES, Math.floor(MAX_PROBE_LOOKAHEAD_BYTES / this.metadata.pieceLength)),
      )
      const desiredCandidates = Math.min(
        maxProbeByBytes,
        Math.max(2, activePeers.length),
      )
      if (candidates.length < desiredCandidates && maxCandidatePiece >= 0) {
        for (
          let p = maxCandidatePiece + 1;
          p < this.metadata.numPieces && candidates.length < desiredCandidates;
          p++
        ) {
          if (!seen.has(p) && canSchedule(p)) {
            candidates.push(p)
            seen.add(p)
          }
        }
      }

      const hasFastPeer = fastestRate >= 64 * 1024
      const slowRateCutoff = fastestRate * 0.2

      const isDegradedPeer = (peer: PeerConnection, rate: number): boolean => {
        if (peer.snubbed) return true
        if (peer.rejectCount >= 3 && peer.blocksDelivered === 0) return true
        if (!hasFastPeer) return false
        if (peer.blocksDelivered > 0 && (rate < slowRateCutoff || peer.avgBlockMs > 250)) return true
        return false
      }

      for (const { peer, rate } of activePeers) {
        const maxQueue = peer.desiredQueueDepth(now, rate)
        const degraded = isDegradedPeer(peer, rate)
        const peerIsFast =
          !degraded && (rate >= 64 * 1024 || (peer.blocksDelivered > 0 && peer.avgBlockMs < 80))

        // Pass 1: fresh / timed-out blocks with whole-piece affinity & slow-peer protection
        const dispatchPass = (allowSharedPiece: boolean): void => {
          for (const pieceIdx of candidates) {
            if (peer.pendingBlocks.size >= maxQueue) return
            if (!peer.canRequestPiece(pieceIdx)) continue
            const avoid = this.pieceAvoidPeers.get(pieceIdx)
            if (avoid?.has(peer)) continue
            const isAwaited = this.pieceWaiters.has(pieceIdx)
            // Never let a proven-slow/degraded peer stall an actively awaited piece when a fast peer can serve it
            if (
              isAwaited &&
              degraded &&
              activePeers.some(
                (ap) =>
                  ap.peer !== peer &&
                  !isDegradedPeer(ap.peer, ap.rate) &&
                  ap.peer.canRequestPiece(pieceIdx),
              )
            ) {
              continue
            }

            const existingPb = this.inProgress.get(pieceIdx)
            if (
              !allowSharedPiece &&
              existingPb?.owner &&
              existingPb.owner !== peer &&
              !existingPb.owner.closed &&
              !existingPb.owner.choked &&
              !existingPb.owner.snubbed
            ) {
              continue
            }
            // Even in shared pass, don't let an unproven or slow peer contaminate a fast peer's piece
            if (
              allowSharedPiece &&
              existingPb?.owner &&
              existingPb.owner !== peer &&
              !existingPb.owner.closed &&
              !existingPb.owner.choked &&
              !existingPb.owner.snubbed &&
              (degraded || (peer.blocksDelivered === 0 && existingPb.owner.blocksDelivered > 0))
            ) {
              continue
            }

            const pb = existingPb ?? this.getOrCreatePieceBuffer(pieceIdx)
            if (pb.length === 0) continue

            for (let blockIdx = 0; blockIdx < pb.totalBlocks && peer.pendingBlocks.size < maxQueue; blockIdx++) {
              if (pb.received[blockIdx]) continue
              const begin = blockIdx * BLOCK_SIZE
              const key = blockKey(pieceIdx, begin)
              const rejUntil = peer.rejectedBlocks.get(key)
              if (rejUntil && now < rejUntil) continue
              const reqMap = pb.requestedBlocks[blockIdx]
              if (reqMap && reqMap.size > 0) {
                let hasFresh = false
                for (const [rp, at] of reqMap) {
                  if (rp.closed || rp.snubbed) {
                    reqMap.delete(rp)
                  } else if (now - at < BLOCK_RETRY_MS) {
                    hasFresh = true
                  }
                }
                if (hasFresh) continue
              }
              const blockLen = Math.min(BLOCK_SIZE, pb.length - begin)
              let nextMap = pb.requestedBlocks[blockIdx]
              if (!nextMap) {
                nextMap = new Map()
                pb.requestedBlocks[blockIdx] = nextMap
              }
              if (!pb.owner || pb.owner.closed || pb.owner.choked || pb.owner.snubbed) {
                pb.owner = peer
              }
              nextMap.set(peer, now)
              peer.requestBlock(pieceIdx, begin, blockLen)
            }
          }
        }

        // First try to claim/continue whole pieces owned by this peer (eliminates mixed-piece contamination & stragglers)
        dispatchPass(false)
        // If a fast peer still has spare pipeline capacity, let it assist remaining awaited/priority pieces
        if (peer.pendingBlocks.size < maxQueue && !degraded) {
          dispatchPass(true)
        }

        // Pass 2: adaptive time-critical endgame duplication (fast peers rescue straggler blocks quickly)
        let soonestEndgameMs = Number.POSITIVE_INFINITY
        if (!degraded && peer.pendingBlocks.size < maxQueue) {
          const adaptiveGraceMs = peerIsFast
            ? Math.max(120, Math.min(ENDGAME_GRACE_MS, Math.round((peer.avgBlockMs || 30) * 6)))
            : ENDGAME_GRACE_MS
          for (const pieceIdx of this.pieceWaiters.keys()) {
            if (peer.pendingBlocks.size >= maxQueue) break
            if (!peer.canRequestPiece(pieceIdx) || this.verifiedPieces.has(pieceIdx)) continue
            const avoid = this.pieceAvoidPeers.get(pieceIdx)
            if (avoid?.has(peer)) continue
            const pb = this.inProgress.get(pieceIdx)
            if (!pb) continue
            for (let blockIdx = 0; blockIdx < pb.totalBlocks && peer.pendingBlocks.size < maxQueue; blockIdx++) {
              if (pb.received[blockIdx]) continue
              const begin = blockIdx * BLOCK_SIZE
              const rejUntil = peer.rejectedBlocks.get(blockKey(pieceIdx, begin))
              if (rejUntil && now < rejUntil) continue
              const reqMap = pb.requestedBlocks[blockIdx]
              if (!reqMap || reqMap.has(peer) || reqMap.size >= 2) continue
              let oldestAt = now
              let holderIsSlowOrUnproven = false
              for (const [holder, at] of reqMap) {
                if (at < oldestAt) oldestAt = at
                if (holder.blocksDelivered === 0 || isDegradedPeer(holder, holder.downloadRate(now))) {
                  holderIsSlowOrUnproven = true
                }
              }
              const grace = holderIsSlowOrUnproven && peerIsFast ? Math.min(adaptiveGraceMs, 80) : adaptiveGraceMs
              const remaining = grace - (now - oldestAt)
              if (remaining > 0) {
                if (remaining < soonestEndgameMs) soonestEndgameMs = remaining
                continue
              }
              const blockLen = Math.min(BLOCK_SIZE, pb.length - begin)
              reqMap.set(peer, now)
              peer.requestBlock(pieceIdx, begin, blockLen)
            }
          }
        }
        if (Number.isFinite(soonestEndgameMs) && !this.endgameTimer && !this.destroyed) {
          this.endgameTimer = setTimeout(() => {
            this.endgameTimer = undefined
            if (!this.destroyed) this.scheduleWork()
          }, Math.max(15, Math.min(soonestEndgameMs + 5, 500)))
        }
      }
    }

    // Optional BEP 19 WebSeed fallback when no peer can serve an actively awaited piece quickly
    if (this.webSeeds.length > 0) {
      for (const pieceIdx of this.pieceWaiters.keys()) {
        if (
          this.verifiedPieces.has(pieceIdx) ||
          this.verifyingPieces.has(pieceIdx) ||
          this.webSeedInFlight.has(pieceIdx)
        ) {
          continue
        }
        const anyPeerCanServe = activePeers.some(({ peer }) => peer.canRequestPiece(pieceIdx))
        const pb = this.inProgress.get(pieceIdx)
        const stalled = pb ? now - pb.lastBlockAt > 3_000 : false
        if (!anyPeerCanServe || stalled) {
          void this.fetchPieceFromWebSeed(pieceIdx)
        }
      }
    }
  }

  onBlockReceived(peer: PeerConnection, piece: number, begin: number, block: Uint8Array): void {
    if (!this.metadata || this.destroyed || this.verifiedPieces.has(piece)) return
    const pb = this.inProgress.get(piece)
    if (!pb || begin + block.length > pb.length) return
    const blockIdx = begin >>> 14
    if (blockIdx >= pb.totalBlocks || (begin & (BLOCK_SIZE - 1)) !== 0) return

    if (!pb.received[blockIdx]) {
      const now = Date.now()
      pb.data.set(block, begin)
      pb.received[blockIdx] = 1
      pb.receivedCount += 1
      pb.blockSources[blockIdx] = peer
      pb.lastBlockAt = now
      this.downloadedBytesTotal += block.length
      this.speedSamples.push({ t: now, bytes: this.downloadedBytesTotal })
      // Cancel duplicate in-flight requests for this block on other peers to save exit bandwidth
      const reqMap = pb.requestedBlocks[blockIdx]
      if (reqMap) {
        for (const other of reqMap.keys()) {
          if (other !== peer && !other.closed) {
            other.cancelBlock(piece, begin, block.length)
          }
        }
        pb.requestedBlocks[blockIdx] = undefined
      }
    }

    if (pb.receivedCount >= pb.totalBlocks) {
      this.inProgress.delete(piece)
      this.verifyingPieces.add(piece)
      const sources = new Set<PeerConnection>()
      for (let i = 0; i < pb.totalBlocks; i++) {
        const src = pb.blockSources[i]
        if (src) sources.add(src)
      }
      void this.verifyAndCompletePiece(piece, pb.data, sources, pb.blockSources)
    } else {
      this.scheduleWork()
    }
  }

  private handlePieceHashMismatch(
    piece: number,
    pieceData: Uint8Array,
    sources: Set<PeerConnection> | null,
    blockSources: Array<PeerConnection | undefined> | null,
  ): void {
    if (!sources || sources.size === 0) return
    if (sources.size === 1) {
      const only = sources.values().next().value
      if (only) this.banPeer(only)
      return
    }
    // Mixed-peer hash failure: snapshot block SHA-256 digests (libtorrent smart_ban)
    // so once the verified piece arrives we ban the exact culprit with 100% accuracy.
    if (blockSources && blockSources.length > 0) {
      if (this.smartBanSnapshots.size >= MAX_SMART_BAN_PIECES) {
        const oldest = this.smartBanSnapshots.keys().next().value
        if (oldest !== undefined) this.smartBanSnapshots.delete(oldest)
      }
      const snap = new Map<number, { peer: PeerConnection; digest: Uint8Array }>()
      for (let idx = 0; idx < blockSources.length; idx++) {
        const src = blockSources[idx]
        if (!src || this.bannedIps.has(src.addr.ipStr)) continue
        const begin = idx * BLOCK_SIZE
        const end = Math.min(pieceData.length, begin + BLOCK_SIZE)
        snap.set(idx, { peer: src, digest: sha256(pieceData.subarray(begin, end)) })
      }
      if (snap.size > 0) this.smartBanSnapshots.set(piece, snap)
    }
    const unproven = [...sources].filter((p) => p.verifiedPieceCount === 0)
    const suspects = unproven.length > 0 ? unproven : [...sources]
    let avoid = this.pieceAvoidPeers.get(piece)
    if (!avoid) {
      avoid = new Set()
      this.pieceAvoidPeers.set(piece, avoid)
    }
    for (const s of suspects) avoid.add(s)
    this.penalizePeers(suspects, false)
  }

  private applySmartBanOnVerified(piece: number, verifiedData: Uint8Array): void {
    const snap = this.smartBanSnapshots.get(piece)
    if (!snap) return
    this.smartBanSnapshots.delete(piece)
    for (const [blockIdx, entry] of snap) {
      if (this.bannedIps.has(entry.peer.addr.ipStr)) continue
      const begin = blockIdx * BLOCK_SIZE
      const end = Math.min(verifiedData.length, begin + BLOCK_SIZE)
      const expected = sha256(verifiedData.subarray(begin, end))
      if (!hashesEqual32(entry.digest, expected)) {
        this.banPeer(entry.peer)
      } else if (entry.peer.hashStrikes > 0) {
        entry.peer.hashStrikes -= 1
      }
    }
  }

  private async verifyAndCompletePiece(
    piece: number,
    pieceData: Uint8Array,
    sources: Set<PeerConnection> | null,
    blockSources: Array<PeerConnection | undefined> | null = null,
  ): Promise<void> {
    const meta = this.metadata
    if (!meta || this.destroyed || this.verifiedPieces.has(piece)) {
      this.verifyingPieces.delete(piece)
      return
    }

    try {
      const verifyV1Padded = async (): Promise<boolean> => {
        if (!meta.pieceHashes) return false
        const v1Len = this.v1PieceByteLength(piece)
        let hashInput = pieceData
        if (pieceData.byteLength < v1Len) {
          const padded = new Uint8Array(v1Len)
          padded.set(pieceData, 0)
          hashInput = padded
        }
        const digest = await sha1Bytes(hashInput)
        if (this.destroyed || this.verifiedPieces.has(piece)) return false
        return bytesEqual(digest, meta.pieceHashes, piece * 20)
      }

      if (meta.version === 'v2') {
        const ref = meta.v2PieceMap.get(piece)
        const verifier = ref ? meta.v2Verifiers.get(ref.fileIndex) : undefined
        if (!ref || !verifier) return
        const res = verifier.verifyPieceData(ref.relPiece, pieceData)
        if (res === 'missing-hash') {
          this.awaitingV2Hash.set(piece, {
            data: pieceData,
            sources: sources ?? new Set(),
            blockSources,
          })
          this.ensureV2PieceHash(piece, Date.now())
          return
        }
        if (res === 'mismatch') {
          this.handlePieceHashMismatch(piece, pieceData, sources, blockSources)
          return
        }
      } else if (meta.version === 'hybrid') {
        const ref = meta.v2PieceMap.get(piece)
        const verifier = ref ? meta.v2Verifiers.get(ref.fileIndex) : undefined
        if (ref && verifier) {
          if (verifier.hasPieceHash(ref.relPiece)) {
            const v2Slice =
              pieceData.byteLength > ref.pieceLength ? pieceData.subarray(0, ref.pieceLength) : pieceData
            let padZeroOk = true
            for (let i = ref.pieceLength; i < pieceData.byteLength; i++) {
              if (pieceData[i] !== 0) {
                padZeroOk = false
                break
              }
            }
            const res = padZeroOk ? verifier.verifyPieceData(ref.relPiece, v2Slice) : 'mismatch'
            if (res === 'mismatch') {
              this.handlePieceHashMismatch(piece, pieceData, sources, blockSources)
              return
            }
          } else if (this.hasAvailableV2HashPeer(piece)) {
            this.awaitingV2Hash.set(piece, {
              data: pieceData,
              sources: sources ?? new Set(),
              blockSources,
            })
            this.ensureV2PieceHash(piece, Date.now())
            return
          } else {
            const ok = await verifyV1Padded()
            if (this.destroyed || this.verifiedPieces.has(piece)) return
            if (!ok) {
              this.handlePieceHashMismatch(piece, pieceData, sources, blockSources)
              return
            }
          }
        } else {
          const ok = await verifyV1Padded()
          if (this.destroyed || this.verifiedPieces.has(piece)) return
          if (!ok) {
            this.handlePieceHashMismatch(piece, pieceData, sources, blockSources)
            return
          }
        }
      } else {
        const ok = await verifyV1Padded()
        if (this.destroyed || this.verifiedPieces.has(piece)) return
        if (!ok) {
          this.handlePieceHashMismatch(piece, pieceData, sources, blockSources)
          return
        }
      }

      if (sources) {
        for (const src of sources) src.verifiedPieceCount += 1
      }
      this.pieceAvoidPeers.delete(piece)
      this.applySmartBanOnVerified(piece, pieceData)
      this.storeVerifiedPiece(piece, pieceData)
      if (this.persistPiece) {
        this.persistedPieces.add(piece)
        void this.persistPiece(piece, pieceData, meta, this.rawMetadataBytes)
          .then((stored) => {
            if (!stored) this.persistedPieces.delete(piece)
          })
          .catch(() => {
            this.persistedPieces.delete(piece)
          })
      }
      if (this.onPieceVerified) {
        try {
          this.onPieceVerified({
            meta,
            rawInfoBytes: this.rawMetadataBytes,
            pieceIndex: piece,
            data: pieceData,
          })
        } catch {
          /* Best-effort bridge tee; never interrupt piece delivery. */
        }
      }
      this.priorityPieces.delete(piece)
      this.verifyingPieces.delete(piece)
      const waiters = this.pieceWaiters.get(piece)
      if (waiters) {
        this.pieceWaiters.delete(piece)
        for (const w of waiters) w.resolve(pieceData)
      }
      this.emit()
    } finally {
      this.verifyingPieces.delete(piece)
      if (!this.destroyed) this.scheduleWork()
    }
  }

  private storeVerifiedPiece(index: number, data: Uint8Array): void {
    if (this.verifiedPieces.has(index)) {
      this.verifiedPieces.delete(index)
      this.verifiedPieces.set(index, data)
      return
    }
    this.verifiedPieces.set(index, data)
    this.verifiedBytes += data.length
    // Evict oldest unused pieces (LRU) if exceeding adaptive RAM cap, keeping actively waited
    // and pinned video edge pieces resident.
    const capBytes = this.effectiveRamCacheCapBytes()
    if (this.verifiedBytes > capBytes) {
      for (const [oldIdx, oldBuf] of this.verifiedPieces) {
        if (
          oldIdx === index ||
          this.priorityPieces.has(oldIdx) ||
          this.pieceWaiters.has(oldIdx) ||
          this.pinnedEdgePieces.has(oldIdx)
        ) {
          continue
        }
        this.verifiedPieces.delete(oldIdx)
        this.verifiedBytes -= oldBuf.length
        if (this.verifiedBytes <= capBytes * 0.75) break
      }
    }
  }

  private buildWebSeedFileUrl(baseUrl: string, meta: ExitTorrentMetadata, spanPath: string): string {
    const encodePath = (p: string) =>
      p
        .split('/')
        .filter(Boolean)
        .map((seg) => encodeURIComponent(seg))
        .join('/')
    const isSingle = meta.files.length === 1
    if (baseUrl.endsWith('/')) {
      return isSingle
        ? `${baseUrl}${encodePath(spanPath)}`
        : `${baseUrl}${encodePath(`${meta.name}/${spanPath}`)}`
    }
    return isSingle ? baseUrl : `${baseUrl}/${encodePath(`${meta.name}/${spanPath}`)}`
  }

  private async fetchPieceFromWebSeed(pieceIndex: number): Promise<void> {
    const meta = this.metadata
    if (!meta || this.destroyed || this.webSeedInFlight.has(pieceIndex)) return
    const pieceLen = this.pieceByteLength(pieceIndex)
    if (pieceLen <= 0) return

    const liveSeeds = this.webSeeds.filter((u) => !this.deadWebSeeds.has(u))
    if (!liveSeeds.length) return

    this.webSeedInFlight.add(pieceIndex)
    try {
      const pieceStart = pieceIndex * meta.pieceLength
      const pieceEnd = pieceStart + pieceLen

      for (const seedUrl of liveSeeds) {
        if (this.destroyed || this.verifiedPieces.has(pieceIndex)) return
        try {
          const out = new Uint8Array(pieceLen)
          let ok = true
          for (const span of meta.rawSpanFiles) {
            const spanEnd = span.offset + span.length
            if (spanEnd <= pieceStart || span.offset >= pieceEnd) continue
            const ovStart = Math.max(pieceStart, span.offset)
            const ovEnd = Math.min(pieceEnd, spanEnd)
            const dstOff = ovStart - pieceStart
            const needLen = ovEnd - ovStart
            if (span.isPad) {
              // Pad regions are zero bytes (already zero-initialized in `out`).
              continue
            }
            const fileStart = ovStart - span.offset
            const fileEndIncl = fileStart + needLen - 1
            const url = this.buildWebSeedFileUrl(seedUrl, meta, span.path)
            const res = await this.net.httpRequestOverTcp(url, {
              signal: this.abortController.signal,
              timeoutMs: 10_000,
              headers: { Range: `bytes=${fileStart}-${fileEndIncl}` },
              maxBytes: Math.max(pieceLen + 65_536, 4 * 1024 * 1024),
            })
            if (res.status === 206 && res.body.length === needLen) {
              out.set(res.body, dstOff)
            } else if (res.status === 200 && res.body.length >= fileEndIncl + 1) {
              out.set(res.body.subarray(fileStart, fileEndIncl + 1), dstOff)
            } else {
              ok = false
              break
            }
          }
          if (!ok) {
            this.deadWebSeeds.add(seedUrl)
            continue
          }
          this.downloadedBytesTotal += out.length
          this.speedSamples.push({ t: Date.now(), bytes: this.downloadedBytesTotal })
          await this.verifyAndCompletePiece(pieceIndex, out, null)
          if (this.verifiedPieces.has(pieceIndex)) return
          // WebSeed returned corrupt data -> mark dead so we don't loop on it
          this.deadWebSeeds.add(seedUrl)
        } catch {
          this.deadWebSeeds.add(seedUrl)
        }
      }
    } finally {
      this.webSeedInFlight.delete(pieceIndex)
    }
  }

  private getSwarmTargets(): Array<{ hashBytes: Uint8Array; swarm: 'v1' | 'v2' }> {
    const out: Array<{ hashBytes: Uint8Array; swarm: 'v1' | 'v2' }> = []
    if (this.infoHashV1Bytes) out.push({ hashBytes: this.infoHashV1Bytes, swarm: 'v1' })
    if (this.infoHashV2TruncBytes) out.push({ hashBytes: this.infoHashV2TruncBytes, swarm: 'v2' })
    return out
  }

  private maybeRefreshDiscovery(): void {
    if (this.destroyed) return
    const now = Date.now()
    // Re-announce due trackers if we have few connected peers
    if (this.peers.size < 4) {
      const due = this.trackerStates.some((t) => t.nextAnnounceAt > 0 && now >= t.nextAnnounceAt)
      if (due) void this.discoverFromTrackers(true)
      if (!this.isPrivateTorrent() && now - this.lastDhtStartAt >= 45_000 && this.dhtLookups.length === 0) {
        this.startDhtLookups()
      }
    }
  }

  private async discoverFromTrackers(onlyDue: boolean): Promise<void> {
    const now = Date.now()
    const targets = this.getSwarmTargets()
    const list = this.trackerStates.slice(0, 8)
    const jobs = list.map(async (state) => {
      if (this.destroyed) return
      if (onlyDue && (state.nextAnnounceAt === 0 || now < state.nextAnnounceAt)) return
      if (this.isPrivateTorrent() && FALLBACK_UDP_TRACKERS.includes(state.url)) return
      state.nextAnnounceAt = now + 120_000
      for (const { hashBytes, swarm } of targets) {
        if (this.destroyed) return
        try {
          if (state.url.startsWith('udp://')) {
            const res = await this.queryUdpTracker(state, hashBytes, swarm, 2)
            if (res.intervalSec > 0) {
              state.nextAnnounceAt = Date.now() + Math.max(30, Math.min(res.intervalSec, 900)) * 1000
            }
            this.addPeers(res.peers)
          } else if (state.url.startsWith('http://')) {
            const res = await this.queryHttpTracker(state.url, hashBytes, swarm, 'started')
            if (res.intervalSec > 0) {
              state.nextAnnounceAt = Date.now() + Math.max(30, Math.min(res.intervalSec, 900)) * 1000
            }
            this.addPeers(res.peers)
          }
        } catch {
          /* Try other trackers + DHT. */
        }
      }
    })
    await Promise.allSettled(jobs)
  }

  private async queryUdpTracker(
    state: TrackerState,
    infoHashBytes: Uint8Array,
    swarm: 'v1' | 'v2',
    eventCode: number, // 0=none, 1=completed, 2=started, 3=stopped
  ): Promise<{ peers: PeerAddr[]; intervalSec: number }> {
    const u = new URL(state.url)
    const port = u.port ? Number(u.port) : 80
    const ips = await this.net.resolveA(u.hostname, this.abortController.signal)
    const trackerIp = ips[0]
    if (!trackerIp || !isRoutableIpv4(trackerIp, this.allowPrivatePeers)) {
      return { peers: [], intervalSec: 0 }
    }
    const sock = this.net.createUdpSocket()
    const leftBytes = this.metadata
      ? Math.max(0, this.metadata.totalLength - this.verifiedBytes)
      : 1024 * 1024 * 1024

    return new Promise<{ peers: PeerAddr[]; intervalSec: number }>((resolve) => {
      let done = false
      const txConnect = (Math.random() * 0x7fffffff) | 0
      const txAnnounce = (Math.random() * 0x7fffffff) | 0
      let connIdHi = 0
      let connIdLo = 0
      let phase: 'connect' | 'announce' = 'connect'
      let retryAttempts = 0

      const finish = (peers: PeerAddr[], intervalSec = 0) => {
        if (done) return
        done = true
        clearTimeout(timer)
        clearTimeout(retryTimer)
        sock.close()
        resolve({ peers, intervalSec })
      }

      const sendConnect = () => {
        const buf = new Uint8Array(16)
        const dv = new DataView(buf.buffer)
        // Protocol ID 0x41727101980
        dv.setUint32(0, 0x00000417)
        dv.setUint32(4, 0x27101980)
        dv.setUint32(8, 0) // action = connect
        dv.setUint32(12, txConnect)
        void sock.send(trackerIp, port, buf)
      }

      const sendAnnounce = () => {
        const buf = new Uint8Array(98)
        const dv = new DataView(buf.buffer)
        dv.setUint32(0, connIdHi)
        dv.setUint32(4, connIdLo)
        dv.setUint32(8, 1) // action = announce
        dv.setUint32(12, txAnnounce)
        buf.set(infoHashBytes, 16)
        buf.set(this.peerId, 36)
        // downloaded (64-bit)
        const dlHi = Math.floor(this.downloadedBytesTotal / 0x1_0000_0000) >>> 0
        const dlLo = this.downloadedBytesTotal >>> 0
        dv.setUint32(56, dlHi)
        dv.setUint32(60, dlLo)
        // left (64-bit)
        const leftHi = Math.floor(leftBytes / 0x1_0000_0000) >>> 0
        const leftLo = leftBytes >>> 0
        dv.setUint32(64, leftHi)
        dv.setUint32(68, leftLo)
        // uploaded = 0 (bytes 72..79)
        dv.setUint32(80, eventCode)
        dv.setUint32(88, (Math.random() * 0xffffffff) >>> 0) // key
        dv.setInt32(92, 50) // num_want
        dv.setUint16(96, 6881) // port
        void sock.send(trackerIp, port, buf)
      }

      sock.onMessage((_srcIp, _srcPort, payload) => {
        if (payload.length < 8) return
        const dv = new DataView(payload.buffer, payload.byteOffset, payload.byteLength)
        const action = dv.getUint32(0)
        const tx = dv.getUint32(4)
        // BEP 15 action=3: tracker error message — stop retrying immediately.
        if (action === 3 && (tx === txConnect || tx === txAnnounce)) {
          finish([])
          return
        }
        if (phase === 'connect' && action === 0 && tx === txConnect && payload.length >= 16) {
          connIdHi = dv.getUint32(8)
          connIdLo = dv.getUint32(12)
          state.udpConn = { ip: trackerIp, port, hi: connIdHi, lo: connIdLo, obtainedAt: Date.now() }
          phase = 'announce'
          sendAnnounce()
        } else if (phase === 'announce' && action === 1 && tx === txAnnounce && payload.length >= 20) {
          const intervalSec = dv.getUint32(8)
          finish(parseCompactPeers(payload.subarray(20), swarm, this.allowPrivatePeers), intervalSec)
        }
      })

      sendConnect()
      let retryTimer = setTimeout(function scheduleRetry() {
        if (done || retryAttempts >= 2) return
        retryAttempts++
        if (phase === 'connect') sendConnect()
        else sendAnnounce()
        retryTimer = setTimeout(scheduleRetry, 1500 * (retryAttempts + 1))
      }, 1500)
      const timer = setTimeout(() => finish([]), 6_500)
    })
  }

  private async queryHttpTracker(
    rawUrl: string,
    infoHashBytes: Uint8Array,
    swarm: 'v1' | 'v2',
    eventName?: 'started' | 'stopped' | 'completed',
  ): Promise<{ peers: PeerAddr[]; intervalSec: number }> {
    const leftBytes = this.metadata
      ? Math.max(0, this.metadata.totalLength - this.verifiedBytes)
      : 1_048_576
    const sep = rawUrl.includes('?') ? '&' : '?'
    const eventParam = eventName ? `&event=${eventName}` : ''
    const fullUrl =
      `${rawUrl}${sep}info_hash=${urlEncodeRawBytes(infoHashBytes)}` +
      `&peer_id=${urlEncodeRawBytes(this.peerId)}&port=6881&uploaded=0` +
      `&downloaded=${this.downloadedBytesTotal}&left=${leftBytes}&compact=1&no_peer_id=1&numwant=50${eventParam}`
    const body = await this.net.httpGetOverTcp(fullUrl, this.abortController.signal, 6_000)
    const dict = asDict(decodeBencode(body))
    if (!dict || dict['failure reason']) return { peers: [], intervalSec: 0 }
    const intervalSec = asNum(dict['min interval']) || asNum(dict.interval) || 0
    if (dict.peers instanceof Uint8Array) {
      return {
        peers: parseCompactPeers(dict.peers, swarm, this.allowPrivatePeers),
        intervalSec,
      }
    }
    if (Array.isArray(dict.peers)) {
      return {
        peers: parseDictPeers(dict.peers, swarm, this.allowPrivatePeers),
        intervalSec,
      }
    }
    return { peers: [], intervalSec }
  }

  private sendBestEffortStopped(): void {
    const targets = this.getSwarmTargets()
    const now = Date.now()
    for (const state of this.trackerStates.slice(0, 4)) {
      if (state.udpConn && now - state.udpConn.obtainedAt < 55_000) {
        const { ip, port, hi, lo } = state.udpConn
        const sock = this.net.createUdpSocket()
        for (const { hashBytes } of targets) {
          const buf = new Uint8Array(98)
          const dv = new DataView(buf.buffer)
          dv.setUint32(0, hi)
          dv.setUint32(4, lo)
          dv.setUint32(8, 1) // announce
          dv.setUint32(12, (Math.random() * 0x7fffffff) | 0)
          buf.set(hashBytes, 16)
          buf.set(this.peerId, 36)
          dv.setUint32(80, 3) // event = stopped
          dv.setUint16(96, 6881)
          void sock.send(ip, port, buf)
        }
        sock.close()
      }
    }
  }

  private startDhtLookups(): void {
    if (this.destroyed || this.isPrivateTorrent() || this.dhtBootstrapNodes.length === 0) return
    for (const d of this.dhtLookups) d.stop()
    this.dhtLookups = []
    this.lastDhtStartAt = Date.now()

    for (const { hashBytes, swarm } of this.getSwarmTargets()) {
      const lookup = new KademliaLookup({
        net: this.net,
        targetHash: hashBytes,
        bootstrapNodes: this.dhtBootstrapNodes,
        allowPrivate: this.allowPrivatePeers,
        signal: this.abortController.signal,
        onPeers: (found) => {
          this.addPeers(
            found.map((p) => ({
              ip: p.ip,
              port: p.port,
              key: `${ipKey(p.ip)}:${p.port}:${swarm}`,
              ipStr: formatIpv4(p.ip),
              swarm,
              isSeed: false,
            })),
          )
        },
      })
      this.dhtLookups.push(lookup)
      void lookup.start().finally(() => {
        this.dhtLookups = this.dhtLookups.filter((x) => x !== lookup)
      })
    }
  }

  destroy(): void {
    if (this.destroyed) return
    this.sendBestEffortStopped()
    this.destroyed = true
    this.abortController.abort()
    if (this.schedulerTimer) {
      clearInterval(this.schedulerTimer)
      this.schedulerTimer = undefined
    }
    if (this.endgameTimer) {
      clearTimeout(this.endgameTimer)
      this.endgameTimer = undefined
    }
    for (const d of this.dhtLookups) d.stop()
    this.dhtLookups = []
    for (const p of [...this.peers]) p.close()
    this.peers.clear()
    for (const w of this.metadataWaiters.splice(0)) w.reject(new Error('Torrent stopped'))
    for (const list of this.pieceWaiters.values()) {
      for (const w of list) w.reject(new Error('Torrent stopped'))
    }
    this.pieceWaiters.clear()
    this.verifiedPieces.clear()
    this.inProgress.clear()
    this.verifyingPieces.clear()
    this.awaitingV2Hash.clear()
    this.pendingHashReqs.clear()
    this.smartBanSnapshots.clear()
    this.pieceAvoidPeers.clear()
    this.listeners.clear()
  }
}

export function formatPeerDebug(addr: PeerAddr): string {
  return `${formatIpv4(addr.ip)}:${addr.port}`
}

export function formatInfoHashHex(bytes: Uint8Array): string {
  return bytesToHex(bytes)
}
