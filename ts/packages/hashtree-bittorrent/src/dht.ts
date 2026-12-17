import { decodeBencode, encodeBencode, type BencodeValue } from './bencode.js'
import { ipKey, type NetTransport, type UdpSocket } from '@hashtree/nvpn-exit'

export const DEFAULT_DHT_BOOTSTRAP_NODES: readonly [string, number][] = [
  ['router.bittorrent.com', 6881],
  ['dht.transmissionbt.com', 6881],
  ['router.utorrent.com', 6881],
]

const TEXT_ENC = new TextEncoder()
const TEXT_DEC = new TextDecoder('utf-8', { fatal: false })

const KADEMLIA_ALPHA = 8
const KADEMLIA_K = 8
const MAX_DHT_QUERIES = 160
const RPC_TIMEOUT_MS = 2_400

export interface DhtPeerEndpoint {
  ip: Uint8Array
  port: number
  key: string
}

interface DhtCandidate {
  key: string
  ip: Uint8Array
  port: number
  nodeId: Uint8Array | null // null for bootstrap nodes until they respond
  state: 'unqueried' | 'inflight' | 'responded' | 'failed'
  sentAt: number
}

function asDict(v: BencodeValue | undefined): Record<string, BencodeValue> | null {
  if (!v || typeof v !== 'object' || Array.isArray(v) || v instanceof Uint8Array) return null
  return v
}

function asStr(v: BencodeValue | undefined): string {
  return v instanceof Uint8Array ? TEXT_DEC.decode(v) : ''
}

export function isRoutableIpv4(ip: Uint8Array, allowPrivate = false): boolean {
  if (ip.length !== 4) return false
  if (ip[0] === 0) return false
  if (allowPrivate) return true
  if (ip[0] === 10 || ip[0] === 127) return false
  if (ip[0] === 169 && ip[1] === 254) return false
  if (ip[0] === 192 && ip[1] === 168) return false
  if (ip[0] === 172 && ip[1] >= 16 && ip[1] <= 31) return false
  if (ip[0] === 100 && ip[1] >= 64 && ip[1] <= 127) return false
  if (ip[0] >= 224) return false
  return true
}

/**
 * Compare two 20-byte Kademlia node IDs by XOR distance to `target` (BEP 5).
 * Returns < 0 if `a` is strictly closer to `target` than `b`.
 */
export function compareXorDistance(
  a: Uint8Array | null,
  b: Uint8Array | null,
  target: Uint8Array,
): number {
  if (a === b) return 0
  if (!a) return 1
  if (!b) return -1
  for (let i = 0; i < 20; i++) {
    const da = a[i] ^ target[i]
    const db = b[i] ^ target[i]
    if (da !== db) return da - db
  }
  return 0
}

export interface DhtLookupOptions {
  net: NetTransport
  targetHash: Uint8Array // 20 bytes
  bootstrapNodes?: readonly [string, number][]
  allowPrivate?: boolean
  maxPeers?: number
  signal?: AbortSignal
  onPeers: (peers: DhtPeerEndpoint[]) => void
}

/**
 * Iterative Kademlia `get_peers` lookup (BEP 5), matching libtorrent's
 * XOR-distance traversal (`kademlia/traversal_algorithm.cpp`).
 */
export class KademliaLookup {
  private readonly net: NetTransport
  private readonly targetHash: Uint8Array
  private readonly bootstrapNodes: readonly [string, number][]
  private readonly allowPrivate: boolean
  private readonly maxPeers: number
  private readonly signal?: AbortSignal
  private readonly onPeers: (peers: DhtPeerEndpoint[]) => void

  private readonly myNodeId = new Uint8Array(20)
  private readonly candidates = new Map<string, DhtCandidate>()
  private readonly inflightTx = new Map<number, { key: string; sentAt: number }>()
  private readonly foundPeers = new Set<string>()
  private sock: UdpSocket | null = null
  private pumpTimer?: ReturnType<typeof setInterval>
  private txCounter = 1
  private totalQueries = 0
  private bootstrapDone = false
  private stopped = false

  constructor(opts: DhtLookupOptions) {
    if (opts.targetHash.length !== 20) throw new Error('DHT target hash must be 20 bytes')
    this.net = opts.net
    this.targetHash = new Uint8Array(opts.targetHash)
    this.bootstrapNodes = opts.bootstrapNodes ?? DEFAULT_DHT_BOOTSTRAP_NODES
    this.allowPrivate = Boolean(opts.allowPrivate)
    this.maxPeers = opts.maxPeers ?? 80
    this.signal = opts.signal
    this.onPeers = opts.onPeers
    crypto.getRandomValues(this.myNodeId)
  }

  async start(): Promise<void> {
    if (this.stopped || this.signal?.aborted || this.bootstrapNodes.length === 0) return
    const sock = this.net.createUdpSocket()
    this.sock = sock

    const onAbort = () => this.stop()
    this.signal?.addEventListener('abort', onAbort, { once: true })

    sock.onMessage((_srcIp, _srcPort, payload) => {
      if (!this.stopped) this.handlePacket(payload)
    })

    this.pumpTimer = setInterval(() => {
      if (this.stopped) return
      this.expireInflight()
      this.pump()
    }, 350)

    await Promise.allSettled(
      this.bootstrapNodes.map(async ([host, port]) => {
        if (this.stopped) return
        try {
          const ips = await this.net.resolveA(host, this.signal)
          if (ips[0] && !this.stopped) {
            this.addCandidate(ips[0], port, null)
            this.pump()
          }
        } catch {
          /* Try remaining bootstrap nodes. */
        }
      }),
    )
    this.bootstrapDone = true
    this.pump()
  }

  private addCandidate(ip: Uint8Array, port: number, nodeId: Uint8Array | null): void {
    if (port <= 0 || port > 65535 || !isRoutableIpv4(ip, this.allowPrivate)) return
    const key = `${ipKey(ip)}:${port}`
    const existing = this.candidates.get(key)
    if (existing) {
      if (!existing.nodeId && nodeId) existing.nodeId = nodeId
      return
    }
    if (this.candidates.size >= 512) return
    this.candidates.set(key, {
      key,
      ip: new Uint8Array(ip),
      port,
      nodeId: nodeId ? new Uint8Array(nodeId) : null,
      state: 'unqueried',
      sentAt: 0,
    })
  }

  private expireInflight(): void {
    const now = Date.now()
    for (const [txId, entry] of [...this.inflightTx.entries()]) {
      if (now - entry.sentAt >= RPC_TIMEOUT_MS) {
        this.inflightTx.delete(txId)
        const cand = this.candidates.get(entry.key)
        if (cand && cand.state === 'inflight') {
          cand.state = 'failed'
        }
      }
    }
  }

  private pump(): void {
    if (this.stopped || !this.sock) return
    if (this.foundPeers.size >= this.maxPeers || this.totalQueries >= MAX_DHT_QUERIES) {
      if (this.inflightTx.size === 0) this.stop()
      return
    }

    // Sort active (non-failed) candidates by XOR distance to targetHash.
    const ranked = [...this.candidates.values()]
      .filter((c) => c.state !== 'failed')
      .sort((a, b) => compareXorDistance(a.nodeId, b.nodeId, this.targetHash))

    // Convergence check: once the K closest known nodes with IDs have all responded, stop.
    const topK = ranked.filter((c) => c.nodeId !== null).slice(0, KADEMLIA_K)
    if (
      topK.length >= KADEMLIA_K &&
      topK.every((c) => c.state === 'responded') &&
      this.inflightTx.size === 0
    ) {
      this.stop()
      return
    }

    const now = Date.now()
    for (const cand of ranked) {
      if (this.inflightTx.size >= KADEMLIA_ALPHA) break
      if (this.totalQueries >= MAX_DHT_QUERIES) break
      if (cand.state !== 'unqueried') continue
      this.sendGetPeers(cand, now)
    }

    // If nothing is inflight and no unqueried candidates remain (and bootstrap finished), we've converged.
    if (this.bootstrapDone && this.inflightTx.size === 0 && !ranked.some((c) => c.state === 'unqueried')) {
      this.stop()
    }
  }

  private sendGetPeers(cand: DhtCandidate, now: number): void {
    if (!this.sock || this.stopped) return
    const txId = this.txCounter++ & 0xffff
    if (txId === 0) this.txCounter = 1
    const t = new Uint8Array([(txId >> 8) & 0xff, txId & 0xff])
    cand.state = 'inflight'
    cand.sentAt = now
    this.totalQueries++
    this.inflightTx.set(txId, { key: cand.key, sentAt: now })
    const msg = encodeBencode({
      t,
      y: TEXT_ENC.encode('q'),
      q: TEXT_ENC.encode('get_peers'),
      a: { id: this.myNodeId, info_hash: this.targetHash },
    })
    void this.sock.send(cand.ip, cand.port, msg)
  }

  private handlePacket(payload: Uint8Array): void {
    try {
      const msg = asDict(decodeBencode(payload))
      if (!msg || asStr(msg.y) !== 'r') return
      const t = msg.t
      if (!(t instanceof Uint8Array) || t.length !== 2) return
      const txId = (t[0] << 8) | t[1]
      const pending = this.inflightTx.get(txId)
      if (!pending) return
      this.inflightTx.delete(txId)

      const r = asDict(msg.r)
      if (!r) return

      const cand = this.candidates.get(pending.key)
      if (cand) {
        cand.state = 'responded'
        if (r.id instanceof Uint8Array && r.id.length === 20) {
          cand.nodeId = new Uint8Array(r.id)
        }
      }

      if (Array.isArray(r.values)) {
        const newlyFound: DhtPeerEndpoint[] = []
        for (const v of r.values) {
          if (!(v instanceof Uint8Array) || v.length !== 6) continue
          const ip = new Uint8Array(v.subarray(0, 4))
          const port = (v[4] << 8) | v[5]
          if (port <= 0 || !isRoutableIpv4(ip, this.allowPrivate)) continue
          const key = `${ipKey(ip)}:${port}`
          if (!this.foundPeers.has(key)) {
            this.foundPeers.add(key)
            newlyFound.push({ ip, port, key })
          }
        }
        if (newlyFound.length) this.onPeers(newlyFound)
      }

      if (r.nodes instanceof Uint8Array && this.foundPeers.size < this.maxPeers) {
        const nodes = r.nodes
        for (let i = 0; i + 26 <= nodes.length; i += 26) {
          const nodeId = nodes.subarray(i, i + 20)
          const ip = nodes.subarray(i + 20, i + 24)
          const port = (nodes[i + 24] << 8) | nodes[i + 25]
          this.addCandidate(ip, port, nodeId)
        }
      }

      this.pump()
    } catch {
      /* Ignore malformed DHT packets. */
    }
  }

  stop(): void {
    if (this.stopped) return
    this.stopped = true
    if (this.pumpTimer) {
      clearInterval(this.pumpTimer)
      this.pumpTimer = undefined
    }
    this.inflightTx.clear()
    this.sock?.close()
    this.sock = null
  }
}
