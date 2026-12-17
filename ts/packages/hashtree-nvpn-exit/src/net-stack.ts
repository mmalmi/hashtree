import type { IpPacketTunnel } from './nvpn-exit.js'

const PROTO_TCP = 6
const PROTO_UDP = 17
const TCP_FIN = 0x01
const TCP_SYN = 0x02
const TCP_RST = 0x04
const TCP_PSH = 0x08
const TCP_ACK = 0x10

// Conservative MSS fitting comfortably inside 1220B IPv4 MTU and FIPS inner framing
// (20 IP + 20 TCP + 12 TCP options + 1100 MSS = 1152B; matches nvpn paid-exit 1110 clamp)
const DEFAULT_TCP_MSS = 1100
const TCP_RCV_WSCALE = 2 // 4x scale -> up to ~256 KiB receive window when negotiated
const TCP_RECV_WINDOW_UNSCALED = 65_535
const TCP_RECV_WINDOW_SCALED = 262_140
const MAX_OOO_SEGMENTS = 256
const MAX_TCP_RETRIES = 6

export function parseIpv4(ip: string): Uint8Array | null {
  const parts = ip.trim().split('.')
  if (parts.length !== 4) return null
  const out = new Uint8Array(4)
  for (let i = 0; i < 4; i++) {
    const n = Number(parts[i])
    if (!Number.isInteger(n) || n < 0 || n > 255 || !/^\d+$/.test(parts[i])) return null
    out[i] = n
  }
  return out
}

export function formatIpv4(bytes: Uint8Array, offset = 0): string {
  return `${bytes[offset]}.${bytes[offset + 1]}.${bytes[offset + 2]}.${bytes[offset + 3]}`
}

export function ipKey(bytes: Uint8Array, offset = 0): number {
  return (
    ((bytes[offset] << 24) |
      (bytes[offset + 1] << 16) |
      (bytes[offset + 2] << 8) |
      bytes[offset + 3]) >>>
    0
  )
}

function onesComplementChecksum(buf: Uint8Array, start: number, len: number, initialSum = 0): number {
  let sum = initialSum
  const end = start + len
  for (let i = start; i < end; i += 2) {
    const hi = buf[i]
    const lo = i + 1 < end ? buf[i + 1] : 0
    sum += (hi << 8) | lo
  }
  while (sum >>> 16) sum = (sum & 0xffff) + (sum >>> 16)
  return (~sum) & 0xffff
}

function transportChecksum(
  srcIp: Uint8Array,
  dstIp: Uint8Array,
  proto: number,
  segment: Uint8Array,
): number {
  let sum =
    ((srcIp[0] << 8) | srcIp[1]) +
    ((srcIp[2] << 8) | srcIp[3]) +
    ((dstIp[0] << 8) | dstIp[1]) +
    ((dstIp[2] << 8) | dstIp[3]) +
    proto +
    segment.length
  while (sum >>> 16) sum = (sum & 0xffff) + (sum >>> 16)
  return onesComplementChecksum(segment, 0, segment.length, sum)
}

function buildIpv4Packet(
  srcIp: Uint8Array,
  dstIp: Uint8Array,
  proto: number,
  ipId: number,
  payload: Uint8Array,
): Uint8Array {
  const totalLen = 20 + payload.length
  const pkt = new Uint8Array(totalLen)
  const dv = new DataView(pkt.buffer)
  pkt[0] = 0x45
  dv.setUint16(2, totalLen)
  dv.setUint16(4, ipId & 0xffff)
  dv.setUint16(6, 0x4000) // Don't Fragment
  pkt[8] = 64
  pkt[9] = proto
  pkt.set(srcIp, 12)
  pkt.set(dstIp, 16)
  dv.setUint16(10, onesComplementChecksum(pkt, 0, 20))
  pkt.set(payload, 20)
  return pkt
}

function seqLe(a: number, b: number): boolean {
  return ((a - b) | 0) <= 0
}
function seqGt(a: number, b: number): boolean {
  return ((a - b) | 0) > 0
}
function seqDiff(a: number, b: number): number {
  return (a - b) | 0
}

export interface UdpSocket {
  readonly localPort: number
  send(dstIp: Uint8Array, dstPort: number, payload: Uint8Array): Promise<void>
  onMessage(handler: (srcIp: Uint8Array, srcPort: number, payload: Uint8Array) => void): () => void
  close(): void
}

export interface TcpSocket {
  readonly localPort: number
  readonly remoteIp: Uint8Array
  readonly remotePort: number
  readonly connected: boolean
  readonly closed: boolean
  write(data: Uint8Array): void
  onData(handler: (chunk: Uint8Array) => void): () => void
  onClose(handler: (err?: Error) => void): () => void
  close(): void
}

interface OutboundSegment {
  seq: number
  flags: number
  payload: Uint8Array
  sentAt: number
  retries: number
  rtoMs: number
}

class TcpConnection implements TcpSocket {
  readonly localPort: number
  readonly remoteIp: Uint8Array
  readonly remotePort: number
  private readonly stack: NetStack
  private state: 'syn_sent' | 'established' | 'fin_wait' | 'closed' = 'syn_sent'
  private sndUna: number
  private sndNxt: number
  private rcvNxt = 0
  private peerMss = DEFAULT_TCP_MSS
  private peerWnd = 32_768
  private peerWscale = 0
  private wscaleNegotiated = false
  private txQueue: Uint8Array[] = []
  private txQueueBytes = 0
  private unacked: OutboundSegment[] = []
  private ooo = new Map<number, Uint8Array>()
  private oooBytes = 0
  private dataHandlers = new Set<(chunk: Uint8Array) => void>()
  private closeHandlers = new Set<(err?: Error) => void>()
  private connectResolve?: () => void
  private connectReject?: (err: Error) => void
  private ackTimer?: ReturnType<typeof setTimeout>
  private unackedRxCount = 0
  private lastDupAckAt = 0
  private peerSackPermitted = false
  private srttMs = 350
  private peerFinSeq: number | null = null

  constructor(
    stack: NetStack,
    localPort: number,
    remoteIp: Uint8Array,
    remotePort: number,
    onConnect: { resolve: () => void; reject: (err: Error) => void },
  ) {
    this.stack = stack
    this.localPort = localPort
    this.remoteIp = new Uint8Array(remoteIp)
    this.remotePort = remotePort
    this.connectResolve = onConnect.resolve
    this.connectReject = onConnect.reject
    const rand = new Uint32Array(1)
    crypto.getRandomValues(rand)
    this.sndUna = rand[0] >>> 0
    this.sndNxt = this.sndUna
  }

  get connected(): boolean {
    return this.state === 'established'
  }

  get closed(): boolean {
    return this.state === 'closed'
  }

  startHandshake(): void {
    const synSeq = this.sndNxt
    this.sndNxt = (this.sndNxt + 1) >>> 0
    const seg: OutboundSegment = {
      seq: synSeq,
      flags: TCP_SYN,
      payload: new Uint8Array(0),
      sentAt: Date.now(),
      retries: 0,
      rtoMs: 700,
    }
    this.unacked.push(seg)
    this.transmit(seg.seq, 0, seg.flags, seg.payload, true)
  }

  write(data: Uint8Array): void {
    if (this.state === 'closed' || this.state === 'fin_wait' || !data.length) return
    this.txQueue.push(data)
    this.txQueueBytes += data.length
    if (this.state === 'established') {
      this.flushTx()
    }
  }

  onData(handler: (chunk: Uint8Array) => void): () => void {
    this.dataHandlers.add(handler)
    return () => this.dataHandlers.delete(handler)
  }

  onClose(handler: (err?: Error) => void): () => void {
    this.closeHandlers.add(handler)
    return () => this.closeHandlers.delete(handler)
  }

  close(): void {
    if (this.state === 'closed') return
    if (this.state === 'established') {
      this.state = 'fin_wait'
      const finSeq = this.sndNxt
      this.sndNxt = (this.sndNxt + 1) >>> 0
      const seg: OutboundSegment = {
        seq: finSeq,
        flags: TCP_FIN | TCP_ACK,
        payload: new Uint8Array(0),
        sentAt: Date.now(),
        retries: 0,
        rtoMs: 600,
      }
      this.unacked.push(seg)
      this.transmit(seg.seq, this.rcvNxt, seg.flags, seg.payload, false)
    }
    this.finish(undefined)
  }

  fail(err: Error): void {
    if (this.state !== 'closed') {
      this.transmit(this.sndNxt, this.rcvNxt, TCP_RST | TCP_ACK, new Uint8Array(0), false)
    }
    this.finish(err)
  }

  tick(now: number): void {
    if (this.state === 'closed') return
    for (const seg of this.unacked) {
      if (now - seg.sentAt >= seg.rtoMs) {
        if (seg.retries >= MAX_TCP_RETRIES) {
          this.finish(new Error('TCP retransmit timeout'))
          return
        }
        seg.retries++
        seg.sentAt = now
        seg.rtoMs = Math.min(4000, Math.round(seg.rtoMs * 1.7))
        const isSyn = (seg.flags & TCP_SYN) !== 0
        this.transmit(seg.seq, isSyn ? 0 : this.rcvNxt, seg.flags, seg.payload, isSyn)
      }
    }
  }

  handleSegment(tcpBytes: Uint8Array): void {
    if (this.state === 'closed' || tcpBytes.length < 20) return
    const dv = new DataView(tcpBytes.buffer, tcpBytes.byteOffset, tcpBytes.byteLength)
    const seq = dv.getUint32(4)
    const ack = dv.getUint32(8)
    const dataOffset = ((tcpBytes[12] >> 4) & 0x0f) * 4
    if (dataOffset < 20 || dataOffset > tcpBytes.length) return
    const flags = tcpBytes[13]
    const wnd = dv.getUint16(14)
    const payload = tcpBytes.subarray(dataOffset)

    if ((flags & TCP_RST) !== 0) {
      this.finish(new Error('TCP connection reset by peer'))
      return
    }

    if (this.state === 'syn_sent') {
      if ((flags & (TCP_SYN | TCP_ACK)) === (TCP_SYN | TCP_ACK) && ack === this.sndNxt) {
        this.parseOptions(tcpBytes.subarray(20, dataOffset))
        this.rcvNxt = (seq + 1) >>> 0
        this.sndUna = ack
        this.peerWnd = Math.max(4096, wnd)
        const synSeg = this.unacked[0]
        if (synSeg) {
          const rtt = Math.max(40, Date.now() - synSeg.sentAt)
          this.srttMs = Math.min(1500, rtt)
        }
        this.unacked = []
        this.state = 'established'
        this.transmit(this.sndNxt, this.rcvNxt, TCP_ACK, new Uint8Array(0), false)
        const res = this.connectResolve
        this.connectResolve = undefined
        this.connectReject = undefined
        res?.()
        this.flushTx()
      }
      return
    }

    // Process ACK
    if ((flags & TCP_ACK) !== 0) {
      if (seqGt(ack, this.sndUna) && seqLe(ack, this.sndNxt)) {
        this.sndUna = ack
        const scaledWnd = this.wscaleNegotiated ? wnd << this.peerWscale : wnd
        this.peerWnd = Math.max(1024, scaledWnd)
        if (this.unacked.length > 0) {
          const now = Date.now()
          if (ack === this.sndNxt) {
            const last = this.unacked[this.unacked.length - 1]
            if (last && last.retries === 0) {
              const sample = Math.max(30, now - last.sentAt)
              this.srttMs = Math.round(this.srttMs * 0.75 + sample * 0.25)
            }
            this.unacked.length = 0
          } else {
            let writeIdx = 0
            for (let i = 0; i < this.unacked.length; i++) {
              const seg = this.unacked[i]
              const segEnd = (seg.seq + seg.payload.length + ((seg.flags & (TCP_SYN | TCP_FIN)) ? 1 : 0)) >>> 0
              if (seqGt(segEnd, ack)) {
                this.unacked[writeIdx++] = seg
              } else if (seg.retries === 0) {
                const sample = Math.max(30, now - seg.sentAt)
                this.srttMs = Math.round(this.srttMs * 0.75 + sample * 0.25)
              }
            }
            this.unacked.length = writeIdx
          }
        }
        this.flushTx()
      }
    }

    // Process incoming payload (in-order + out-of-order reassembly)
    let needsImmediateAck = false
    if (payload.length > 0) {
      const diff = seqDiff(seq, this.rcvNxt)
      if (diff === 0) {
        this.deliverInOrder(payload)
      } else if (diff < 0) {
        // Overlapping retransmission: trim already-received prefix
        const overlap = -diff
        if (overlap < payload.length) {
          this.deliverInOrder(payload.subarray(overlap))
        } else {
          // Pure duplicate packet -> rate-limited ACK so peer advances without causing an ACK storm
          const now = Date.now()
          if (now - this.lastDupAckAt >= 40) {
            this.lastDupAckAt = now
            needsImmediateAck = true
          }
        }
      } else if (
        diff > 0 &&
        diff <= (this.wscaleNegotiated ? TCP_RECV_WINDOW_SCALED : TCP_RECV_WINDOW_UNSCALED) &&
        this.ooo.size < MAX_OOO_SEGMENTS
      ) {
        // Out-of-order future segment -> buffer & send immediate SACK dup-ACK (rate-limited if dup)
        const existing = this.ooo.get(seq)
        if (!existing || existing.length < payload.length) {
          this.oooBytes += payload.length - (existing?.length ?? 0)
          this.ooo.set(seq, new Uint8Array(payload))
          needsImmediateAck = true
        } else {
          const now = Date.now()
          if (now - this.lastDupAckAt >= 40) {
            this.lastDupAckAt = now
            needsImmediateAck = true
          }
        }
      }
    }

    // Record FIN sequence even if it arrives out-of-order ahead of earlier data segments.
    if ((flags & TCP_FIN) !== 0) {
      this.peerFinSeq = (seq + payload.length) >>> 0
    }

    // Check if we have now received all bytes up to peer's FIN.
    if (this.peerFinSeq !== null && this.peerFinSeq === this.rcvNxt) {
      this.peerFinSeq = null
      this.rcvNxt = (this.rcvNxt + 1) >>> 0
      this.transmit(this.sndNxt, this.rcvNxt, TCP_ACK, new Uint8Array(0), false)
      this.transmit(this.sndNxt, this.rcvNxt, TCP_FIN | TCP_ACK, new Uint8Array(0), false)
      this.finish(undefined)
      return
    }

    if (needsImmediateAck) {
      this.sendAckNow()
    } else if (payload.length > 0) {
      this.unackedRxCount++
      if (this.unackedRxCount >= 2) {
        this.sendAckNow()
      } else if (!this.ackTimer) {
        this.ackTimer = setTimeout(() => {
          this.ackTimer = undefined
          if (this.state === 'established') this.sendAckNow()
        }, 25)
      }
    }
  }

  private deliverInOrder(chunk: Uint8Array): void {
    this.rcvNxt = (this.rcvNxt + chunk.length) >>> 0
    this.emitData(chunk)
    // Drain any contiguous buffered out-of-order segments (O(1) exact-seq fast path first)
    while (this.ooo.size > 0 && this.state !== 'closed') {
      const exact = this.ooo.get(this.rcvNxt)
      if (exact) {
        this.ooo.delete(this.rcvNxt)
        this.oooBytes = Math.max(0, this.oooBytes - exact.length)
        this.rcvNxt = (this.rcvNxt + exact.length) >>> 0
        this.emitData(exact)
        continue
      }
      let progressed = false
      for (const [segSeq, segBytes] of this.ooo) {
        const diff = seqDiff(segSeq, this.rcvNxt)
        if (diff === 0) {
          this.ooo.delete(segSeq)
          this.oooBytes = Math.max(0, this.oooBytes - segBytes.length)
          this.rcvNxt = (this.rcvNxt + segBytes.length) >>> 0
          this.emitData(segBytes)
          progressed = true
          break
        } else if (diff < 0) {
          this.ooo.delete(segSeq)
          this.oooBytes = Math.max(0, this.oooBytes - segBytes.length)
          const overlap = -diff
          if (overlap < segBytes.length) {
            const tail = segBytes.subarray(overlap)
            this.rcvNxt = (this.rcvNxt + tail.length) >>> 0
            this.emitData(tail)
            progressed = true
            break
          }
        }
      }
      if (!progressed) break
    }
  }

  private emitData(chunk: Uint8Array): void {
    for (const h of this.dataHandlers) {
      try {
        h(chunk)
      } catch {
        /* Isolate listener errors. */
      }
    }
  }

  private sendAckNow(): void {
    if (this.ackTimer) {
      clearTimeout(this.ackTimer)
      this.ackTimer = undefined
    }
    this.unackedRxCount = 0
    this.transmit(this.sndNxt, this.rcvNxt, TCP_ACK, new Uint8Array(0), false)
  }

  private flushTx(): void {
    if (this.state !== 'established' || !this.txQueue.length) return
    const inFlight = (this.sndNxt - this.sndUna) >>> 0
    let avail = Math.max(0, Math.min(this.peerWnd, 65_536) - inFlight)
    const mss = Math.min(this.peerMss, DEFAULT_TCP_MSS)

    while (avail > 0 && this.txQueue.length > 0) {
      const head = this.txQueue[0]
      const take = Math.min(head.length, mss, avail)
      const slice = take === head.length ? this.txQueue.shift()! : head.subarray(0, take)
      if (take < head.length) {
        this.txQueue[0] = head.subarray(take)
      }
      this.txQueueBytes -= slice.length
      avail -= slice.length

      const seg: OutboundSegment = {
        seq: this.sndNxt,
        flags: TCP_ACK | TCP_PSH,
        payload: slice,
        sentAt: Date.now(),
        retries: 0,
        rtoMs: Math.max(450, Math.min(2000, this.srttMs * 2)),
      }
      this.sndNxt = (this.sndNxt + slice.length) >>> 0
      this.unacked.push(seg)
      this.transmit(seg.seq, this.rcvNxt, seg.flags, seg.payload, false)
    }
  }

  private buildSackRanges(): Array<[number, number]> {
    if (!this.peerSackPermitted || this.ooo.size === 0) return []
    const items: Array<[number, number]> = []
    for (const [s, b] of this.ooo) {
      if (seqGt(s, this.rcvNxt)) {
        items.push([s >>> 0, (s + b.length) >>> 0])
      }
    }
    items.sort((a, b) => seqDiff(a[0], b[0]))
    const merged: Array<[number, number]> = []
    for (const [l, r] of items) {
      const prev = merged[merged.length - 1]
      if (prev && seqLe(l, prev[1])) {
        if (seqGt(r, prev[1])) prev[1] = r
      } else {
        merged.push([l, r])
        if (merged.length >= 3) break
      }
    }
    return merged
  }

  private parseOptions(opts: Uint8Array): void {
    let i = 0
    while (i < opts.length) {
      const kind = opts[i]
      if (kind === 0) break
      if (kind === 1) {
        i++
        continue
      }
      if (i + 1 >= opts.length) break
      const len = opts[i + 1]
      if (len < 2 || i + len > opts.length) break
      if (kind === 2 && len === 4) {
        const mss = (opts[i + 2] << 8) | opts[i + 3]
        if (mss >= 536) this.peerMss = Math.min(mss, DEFAULT_TCP_MSS)
      } else if (kind === 3 && len === 3) {
        this.peerWscale = Math.min(14, opts[i + 2])
        this.wscaleNegotiated = true
      } else if (kind === 4 && len === 2) {
        this.peerSackPermitted = true
      }
      i += len
    }
  }

  private transmit(
    seq: number,
    ack: number,
    flags: number,
    payload: Uint8Array,
    includeSynOpts: boolean,
  ): void {
    const sackRanges = !includeSynOpts && payload.length === 0 && (flags & TCP_ACK) !== 0 ? this.buildSackRanges() : []
    // SYN opts: MSS (4B) + SACK-Permitted (2B) + NOP (1B) + WScale (3B) + NOP (1B) + NOP (1B) = 12B
    // SACK opts: NOP (1B) + NOP (1B) + kind=5 (1B) + len (1B) + 8B * ranges
    const optLen = includeSynOpts ? 12 : sackRanges.length > 0 ? 4 + sackRanges.length * 8 : 0
    const headerLen = 20 + optLen
    const seg = new Uint8Array(headerLen + payload.length)
    const dv = new DataView(seg.buffer)
    dv.setUint16(0, this.localPort)
    dv.setUint16(2, this.remotePort)
    dv.setUint32(4, seq >>> 0)
    dv.setUint32(8, ack >>> 0)
    seg[12] = (headerLen / 4) << 4
    seg[13] = flags
    let advertWnd: number
    if (includeSynOpts) {
      // RFC 7323: SYN window field is never scaled.
      advertWnd = TCP_RECV_WINDOW_UNSCALED
    } else if (this.wscaleNegotiated) {
      const avail = Math.max(
        4096,
        TCP_RECV_WINDOW_SCALED - Math.min(this.oooBytes, TCP_RECV_WINDOW_SCALED - 4096),
      )
      advertWnd = Math.min(65_535, avail >>> TCP_RCV_WSCALE)
    } else {
      advertWnd = Math.max(
        4096,
        TCP_RECV_WINDOW_UNSCALED - Math.min(this.oooBytes, TCP_RECV_WINDOW_UNSCALED - 4096),
      )
    }
    dv.setUint16(14, advertWnd)
    if (includeSynOpts) {
      seg[20] = 2 // MSS
      seg[21] = 4
      dv.setUint16(22, DEFAULT_TCP_MSS)
      seg[24] = 4 // SACK-Permitted
      seg[25] = 2
      seg[26] = 1 // NOP
      seg[27] = 3 // Window Scale (RFC 7323)
      seg[28] = 3
      seg[29] = TCP_RCV_WSCALE
      seg[30] = 1 // NOP
      seg[31] = 1 // NOP
    } else if (sackRanges.length > 0) {
      seg[20] = 1 // NOP
      seg[21] = 1 // NOP
      seg[22] = 5 // SACK
      seg[23] = 2 + sackRanges.length * 8
      let pos = 24
      for (const [left, right] of sackRanges) {
        dv.setUint32(pos, left >>> 0)
        dv.setUint32(pos + 4, right >>> 0)
        pos += 8
      }
    }
    if (payload.length) seg.set(payload, headerLen)
    const csum = transportChecksum(this.stack.localIp, this.remoteIp, PROTO_TCP, seg)
    dv.setUint16(16, csum)
    void this.stack.sendIpv4(this.remoteIp, PROTO_TCP, seg)
  }

  private finish(err?: Error): void {
    if (this.state === 'closed') return
    this.state = 'closed'
    if (this.ackTimer) {
      clearTimeout(this.ackTimer)
      this.ackTimer = undefined
    }
    this.ooo.clear()
    this.oooBytes = 0
    this.txQueue = []
    this.unacked = []
    this.stack.unregisterTcp(this.localPort, this.remoteIp, this.remotePort)
    const rej = this.connectReject
    this.connectResolve = undefined
    this.connectReject = undefined
    if (rej) rej(err ?? new Error('TCP closed before connect'))
    for (const h of this.closeHandlers) {
      try {
        h(err)
      } catch {
        /* Isolate listener errors. */
      }
    }
    this.dataHandlers.clear()
    this.closeHandlers.clear()
  }
}

function encodeDnsQuery(txId: number, hostname: string): Uint8Array {
  const labels = hostname
    .replace(/\.$/, '')
    .split('.')
    .filter(Boolean)
  const parts: number[] = [
    (txId >> 8) & 0xff,
    txId & 0xff,
    0x01,
    0x00, // RD=1
    0x00,
    0x01, // QDCOUNT=1
    0x00,
    0x00,
    0x00,
    0x00,
    0x00,
    0x00,
  ]
  for (const label of labels) {
    const bytes = new TextEncoder().encode(label)
    parts.push(bytes.length, ...bytes)
  }
  parts.push(0x00, 0x00, 0x01, 0x00, 0x01) // QTYPE=A, QCLASS=IN
  return Uint8Array.from(parts)
}

function parseDnsARecords(packet: Uint8Array, expectedTxId: number): Uint8Array[] {
  if (packet.length < 12) return []
  const dv = new DataView(packet.buffer, packet.byteOffset, packet.byteLength)
  if (dv.getUint16(0) !== expectedTxId) return []
  const qdCount = dv.getUint16(4)
  const anCount = dv.getUint16(6)
  let pos = 12

  const skipName = () => {
    let jumps = 0
    while (pos < packet.length && jumps < 32) {
      const len = packet[pos]
      if (len === 0) {
        pos++
        return
      }
      if ((len & 0xc0) === 0xc0) {
        pos += 2
        return
      }
      pos += 1 + len
      jumps++
    }
  }

  for (let q = 0; q < qdCount && pos < packet.length; q++) {
    skipName()
    pos += 4 // QTYPE + QCLASS
  }

  const out: Uint8Array[] = []
  for (let a = 0; a < anCount && pos + 10 <= packet.length; a++) {
    skipName()
    if (pos + 10 > packet.length) break
    const rtype = dv.getUint16(pos)
    const rclass = dv.getUint16(pos + 2)
    const rdlen = dv.getUint16(pos + 8)
    pos += 10
    if (pos + rdlen > packet.length) break
    if (rtype === 1 && rclass === 1 && rdlen === 4) {
      out.push(new Uint8Array(packet.subarray(pos, pos + 4)))
    }
    pos += rdlen
  }
  return out
}

function decodeChunkedBody(raw: Uint8Array, maxBytes: number): Uint8Array {
  const chunks: Uint8Array[] = []
  let total = 0
  let pos = 0
  while (pos < raw.length) {
    let lineEnd = -1
    for (let i = pos; i + 1 < raw.length; i++) {
      if (raw[i] === 13 && raw[i + 1] === 10) {
        lineEnd = i
        break
      }
    }
    if (lineEnd < 0) break
    const sizeLine = new TextDecoder().decode(raw.subarray(pos, lineEnd)).split(';')[0].trim()
    const chunkSize = Number.parseInt(sizeLine, 16)
    if (!Number.isFinite(chunkSize) || chunkSize < 0) {
      throw new Error('Invalid chunked HTTP encoding')
    }
    pos = lineEnd + 2
    if (chunkSize === 0) break
    if (pos + chunkSize > raw.length || total + chunkSize > maxBytes) {
      throw new Error('Truncated or oversized chunked HTTP response')
    }
    chunks.push(raw.subarray(pos, pos + chunkSize))
    total += chunkSize
    pos += chunkSize
    if (pos + 1 < raw.length && raw[pos] === 13 && raw[pos + 1] === 10) pos += 2
  }
  const out = new Uint8Array(total)
  let off = 0
  for (const c of chunks) {
    out.set(c, off)
    off += c.length
  }
  return out
}

async function gunzipBytes(bytes: Uint8Array, maxBytes: number): Promise<Uint8Array> {
  if (typeof DecompressionStream === 'undefined') {
    throw new Error('Gzip decompression unavailable')
  }
  const ds = new DecompressionStream('gzip')
  const writer = ds.writable.getWriter()
  const copy = new Uint8Array(bytes.byteLength)
  copy.set(bytes)
  void writer.write(copy).then(() => writer.close()).catch(() => {})
  const reader = ds.readable.getReader()
  const chunks: Uint8Array[] = []
  let total = 0
  while (true) {
    const { done, value } = await reader.read()
    if (done) break
    if (!value) continue
    total += value.byteLength
    if (total > maxBytes) {
      await reader.cancel().catch(() => {})
      throw new Error('Decompressed HTTP response too large')
    }
    chunks.push(value)
  }
  const out = new Uint8Array(total)
  let off = 0
  for (const c of chunks) {
    out.set(c, off)
    off += c.length
  }
  return out
}

function hasCompleteHttpMessage(chunks: readonly Uint8Array[], totalBytes: number): boolean {
  if (totalBytes < 4) return false
  const all = new Uint8Array(totalBytes)
  let off = 0
  for (const c of chunks) {
    all.set(c, off)
    off += c.length
  }
  let headerEnd = -1
  for (let i = 0; i + 3 < all.length; i++) {
    if (all[i] === 13 && all[i + 1] === 10 && all[i + 2] === 13 && all[i + 3] === 10) {
      headerEnd = i
      break
    }
  }
  if (headerEnd < 0) return false
  const headerText = new TextDecoder('latin1').decode(all.subarray(0, headerEnd))
  const lines = headerText.split('\r\n')
  let contentLength: number | null = null
  let isChunked = false
  for (let i = 1; i < lines.length; i++) {
    const colon = lines[i].indexOf(':')
    if (colon <= 0) continue
    const k = lines[i].slice(0, colon).trim().toLowerCase()
    const v = lines[i].slice(colon + 1).trim()
    if (k === 'content-length') {
      const parsed = Number(v)
      if (Number.isInteger(parsed) && parsed >= 0) contentLength = parsed
    } else if (k === 'transfer-encoding' && v.toLowerCase().includes('chunked')) {
      isChunked = true
    }
  }
  const bodyLen = totalBytes - (headerEnd + 4)
  if (contentLength !== null) {
    return bodyLen >= contentLength
  }
  if (isChunked && bodyLen >= 5) {
    const body = all.subarray(headerEnd + 4)
    let pos = 0
    while (pos < body.length) {
      let lineEnd = -1
      for (let i = pos; i + 1 < body.length; i++) {
        if (body[i] === 13 && body[i + 1] === 10) {
          lineEnd = i
          break
        }
      }
      if (lineEnd < 0) return false
      const sizeHex = new TextDecoder('latin1').decode(body.subarray(pos, lineEnd)).split(';')[0].trim()
      const chunkSize = Number.parseInt(sizeHex, 16)
      if (!Number.isFinite(chunkSize) || chunkSize < 0) return false
      pos = lineEnd + 2
      if (chunkSize === 0) {
        return pos + 2 <= body.length && body[pos] === 13 && body[pos + 1] === 10
      }
      if (pos + chunkSize + 2 > body.length) return false
      pos += chunkSize + 2
    }
  }
  return false
}

async function parseHttpResponse(
  raw: Uint8Array,
  maxBytes: number,
): Promise<{ status: number; headers: Record<string, string>; body: Uint8Array }> {
  let headerEnd = -1
  for (let i = 0; i + 3 < raw.length; i++) {
    if (raw[i] === 13 && raw[i + 1] === 10 && raw[i + 2] === 13 && raw[i + 3] === 10) {
      headerEnd = i
      break
    }
  }
  if (headerEnd < 0) {
    return { status: 200, headers: {}, body: raw.subarray(0, Math.min(raw.length, maxBytes)) }
  }
  const headerText = new TextDecoder('latin1').decode(raw.subarray(0, headerEnd))
  const lines = headerText.split('\r\n')
  const statusMatch = (lines[0] ?? '').match(/^HTTP\/\d\.\d\s+(\d{3})/i)
  const status = statusMatch ? Number(statusMatch[1]) : 200
  const headers: Record<string, string> = {}
  for (let i = 1; i < lines.length; i++) {
    const colon = lines[i].indexOf(':')
    if (colon <= 0) continue
    const k = lines[i].slice(0, colon).trim().toLowerCase()
    const v = lines[i].slice(colon + 1).trim()
    headers[k] = v
  }
  let body = raw.subarray(headerEnd + 4)
  if ((headers['transfer-encoding'] ?? '').toLowerCase().includes('chunked')) {
    body = decodeChunkedBody(body, maxBytes)
  } else if (body.length > maxBytes) {
    throw new Error('HTTP response too large')
  }
  if ((headers['content-encoding'] ?? '').toLowerCase().includes('gzip') && body.length > 0) {
    body = await gunzipBytes(body, maxBytes)
  }
  return { status, headers, body }
}

export class NetStack {
  readonly tunnel: IpPacketTunnel
  readonly localIp: Uint8Array
  private readonly localIpKey: number
  private nextPort = 40_000 + Math.floor(Math.random() * 15_000)
  private nextIpId = 1
  private readonly udpSockets = new Map<
    number,
    Set<(srcIp: Uint8Array, srcPort: number, payload: Uint8Array) => void>
  >()
  private readonly tcpConns = new Map<string, TcpConnection>()
  private readonly dnsCache = new Map<string, { ips: Uint8Array[]; expiresAt: number }>()
  private readonly unsubPacket: () => void
  private timer: ReturnType<typeof setInterval> | null = null
  private disposed = false

  constructor(tunnel: IpPacketTunnel) {
    this.tunnel = tunnel
    this.localIp = tunnel.localIp
    this.localIpKey = ipKey(this.localIp)
    this.unsubPacket = tunnel.onPacket((pkt) => this.handleInboundIpv4(pkt))
  }

  private ensureTimer(): void {
    if (this.timer || this.disposed) return
    this.timer = setInterval(() => {
      if (this.tcpConns.size === 0) {
        this.maybeStopTimer()
        return
      }
      const now = Date.now()
      for (const conn of [...this.tcpConns.values()]) {
        conn.tick(now)
      }
    }, 100)
  }

  private maybeStopTimer(): void {
    if (this.timer && (this.disposed || this.tcpConns.size === 0)) {
      clearInterval(this.timer)
      this.timer = null
    }
  }

  private allocPort(): number {
    for (let i = 0; i < 20_000; i++) {
      const p = this.nextPort
      this.nextPort = p >= 62_000 ? 40_000 : p + 1
      if (!this.udpSockets.has(p)) return p
    }
    throw new Error('No ephemeral ports available')
  }

  private tcpKey(localPort: number, remoteIp: Uint8Array, remotePort: number): string {
    return `${localPort}:${ipKey(remoteIp)}:${remotePort}`
  }

  sendIpv4(dstIp: Uint8Array, proto: number, payload: Uint8Array): Promise<void> {
    if (this.disposed) return Promise.resolve()
    const id = this.nextIpId++
    const pkt = buildIpv4Packet(this.localIp, dstIp, proto, id, payload)
    return this.tunnel.sendPacket(pkt).catch(() => {})
  }

  unregisterTcp(localPort: number, remoteIp: Uint8Array, remotePort: number): void {
    this.tcpConns.delete(this.tcpKey(localPort, remoteIp, remotePort))
    this.maybeStopTimer()
  }

  createUdpSocket(): UdpSocket {
    const localPort = this.allocPort()
    const handlers = new Set<(srcIp: Uint8Array, srcPort: number, payload: Uint8Array) => void>()
    this.udpSockets.set(localPort, handlers)
    return {
      localPort,
      send: async (dstIp: Uint8Array, dstPort: number, payload: Uint8Array) => {
        const udpLen = 8 + payload.length
        const seg = new Uint8Array(udpLen)
        const dv = new DataView(seg.buffer)
        dv.setUint16(0, localPort)
        dv.setUint16(2, dstPort)
        dv.setUint16(4, udpLen)
        seg.set(payload, 8)
        const csum = transportChecksum(this.localIp, dstIp, PROTO_UDP, seg)
        dv.setUint16(6, csum === 0 ? 0xffff : csum)
        await this.sendIpv4(dstIp, PROTO_UDP, seg)
      },
      onMessage: (handler) => {
        handlers.add(handler)
        return () => handlers.delete(handler)
      },
      close: () => {
        handlers.clear()
        this.udpSockets.delete(localPort)
      },
    }
  }

  async resolveA(hostname: string, signal?: AbortSignal): Promise<Uint8Array[]> {
    const clean = hostname.trim().toLowerCase()
    const literal = parseIpv4(clean)
    if (literal) return [literal]

    const cached = this.dnsCache.get(clean)
    if (cached && cached.expiresAt > Date.now()) return cached.ips

    const sock = this.createUdpSocket()
    const txId = (Math.random() * 0xffff) | 0
    const query = encodeDnsQuery(txId, clean)
    const dnsServers = [new Uint8Array([1, 1, 1, 1]), new Uint8Array([8, 8, 8, 8])]

    return new Promise<Uint8Array[]>((resolve, reject) => {
      let done = false
      const finish = (ips?: Uint8Array[], err?: Error) => {
        if (done) return
        done = true
        clearTimeout(retryTimer)
        clearTimeout(timeoutTimer)
        signal?.removeEventListener('abort', onAbort)
        sock.close()
        if (ips && ips.length) {
          this.dnsCache.set(clean, { ips, expiresAt: Date.now() + 10 * 60_000 })
          resolve(ips)
        } else {
          reject(err ?? new Error(`DNS lookup failed for ${clean}`))
        }
      }
      const onAbort = () => finish(undefined, new Error('DNS lookup aborted'))
      signal?.addEventListener('abort', onAbort, { once: true })

      sock.onMessage((_srcIp, srcPort, payload) => {
        if (srcPort !== 53) return
        const ips = parseDnsARecords(payload, txId)
        if (ips.length) finish(ips)
      })

      void sock.send(dnsServers[0], 53, query)
      const retryTimer = setTimeout(() => {
        if (!done) void sock.send(dnsServers[1], 53, query)
      }, 1200)
      const timeoutTimer = setTimeout(() => {
        finish(undefined, new Error(`DNS timeout for ${clean}`))
      }, 4500)
    })
  }

  connectTcp(
    remoteIp: Uint8Array,
    remotePort: number,
    timeoutMs = 7_000,
    signal?: AbortSignal,
  ): Promise<TcpSocket> {
    if (this.disposed) return Promise.reject(new Error('NetStack disposed'))
    if (signal?.aborted) return Promise.reject(new Error('TCP connect aborted'))
    const localPort = this.allocPort()
    const key = this.tcpKey(localPort, remoteIp, remotePort)

    return new Promise<TcpSocket>((resolve, reject) => {
      let settled = false
      const cleanup = () => {
        clearTimeout(timer)
        signal?.removeEventListener('abort', onAbort)
      }
      const conn = new TcpConnection(this, localPort, remoteIp, remotePort, {
        resolve: () => {
          if (settled) return
          settled = true
          cleanup()
          resolve(conn)
        },
        reject: (err) => {
          if (settled) return
          settled = true
          cleanup()
          reject(err)
        },
      })
      const onAbort = () => conn.fail(new Error('TCP connect aborted'))
      signal?.addEventListener('abort', onAbort, { once: true })
      const timer = setTimeout(() => {
        conn.fail(new Error(`TCP connect timeout to ${formatIpv4(remoteIp)}:${remotePort}`))
      }, timeoutMs)

      this.tcpConns.set(key, conn)
      this.ensureTimer()
      conn.startHandshake()
    })
  }

  async httpRequestOverTcp(
    urlStr: string,
    opts: {
      signal?: AbortSignal
      timeoutMs?: number
      headers?: Record<string, string>
      maxBytes?: number
      maxRedirects?: number
    } = {},
  ): Promise<{ status: number; headers: Record<string, string>; body: Uint8Array }> {
    const timeoutMs = opts.timeoutMs ?? 8_000
    const maxBytes = opts.maxBytes ?? 512 * 1024
    const maxRedirects = opts.maxRedirects ?? 4
    let currentUrl = urlStr

    for (let redirectCount = 0; redirectCount <= maxRedirects; redirectCount++) {
      const u = new URL(currentUrl)
      if (u.protocol !== 'http:') {
        throw new Error(`HTTP over raw TCP only supports http:// (got ${u.protocol})`)
      }
      const port = u.port ? Number(u.port) : 80
      const ips = await this.resolveA(u.hostname, opts.signal)
      const sock = await this.connectTcp(ips[0], port, timeoutMs, opts.signal)

      const rawResp = await new Promise<Uint8Array>((resolve, reject) => {
        const chunks: Uint8Array[] = []
        let total = 0
        let done = false
        const finish = (err?: Error) => {
          if (done) return
          done = true
          clearTimeout(timer)
          opts.signal?.removeEventListener('abort', onAbort)
          sock.close()
          if (err) {
            reject(err)
            return
          }
          const all = new Uint8Array(total)
          let off = 0
          for (const c of chunks) {
            all.set(c, off)
            off += c.length
          }
          resolve(all)
        }
        const onAbort = () => finish(new Error('HTTP GET aborted'))
        opts.signal?.addEventListener('abort', onAbort, { once: true })
        const timer = setTimeout(() => finish(new Error('HTTP GET timeout')), timeoutMs)

        sock.onData((chunk) => {
          if (total + chunk.length > maxBytes + 64 * 1024) {
            finish(new Error('HTTP response too large'))
            return
          }
          chunks.push(chunk)
          total += chunk.length
          if (hasCompleteHttpMessage(chunks, total)) {
            finish()
          }
        })
        sock.onClose(() => finish())

        const extraLines: string[] = []
        if (opts.headers) {
          for (const [k, v] of Object.entries(opts.headers)) {
            if (!/[\r\n]/.test(k) && !/[\r\n]/.test(v)) {
              extraLines.push(`${k}: ${v}`)
            }
          }
        }
        const reqPath = `${u.pathname || '/'}${u.search}`
        const reqLines = [
          `GET ${reqPath} HTTP/1.1`,
          `Host: ${u.host}`,
          'User-Agent: IrisTorrents/1',
          'Accept-Encoding: identity',
          'Connection: close',
          ...extraLines,
          '',
          '',
        ]
        sock.write(new TextEncoder().encode(reqLines.join('\r\n')))
      })

      const parsed = await parseHttpResponse(rawResp, maxBytes)
      if (
        (parsed.status === 301 ||
          parsed.status === 302 ||
          parsed.status === 303 ||
          parsed.status === 307 ||
          parsed.status === 308) &&
        parsed.headers.location &&
        redirectCount < maxRedirects
      ) {
        currentUrl = new URL(parsed.headers.location, currentUrl).href
        continue
      }
      return parsed
    }
    throw new Error('Too many HTTP redirects')
  }

  async httpGetOverTcp(urlStr: string, signal?: AbortSignal, timeoutMs = 8_000): Promise<Uint8Array> {
    const res = await this.httpRequestOverTcp(urlStr, { signal, timeoutMs })
    if (res.status < 200 || res.status >= 300) {
      throw new Error(`HTTP tracker returned status ${res.status}`)
    }
    return res.body
  }

  private handleInboundIpv4(pkt: Uint8Array): void {
    if (this.disposed || pkt.length < 20) return
    if ((pkt[0] >> 4) !== 4) return
    const ihl = (pkt[0] & 0x0f) * 4
    if (ihl < 20 || ihl > pkt.length) return
    const dv = new DataView(pkt.buffer, pkt.byteOffset, pkt.byteLength)
    const totalLen = dv.getUint16(2)
    if (totalLen < ihl || totalLen > pkt.length) return
    if (ipKey(pkt, 16) !== this.localIpKey) return

    const proto = pkt[9]
    const srcIp = pkt.subarray(12, 16)
    const body = pkt.subarray(ihl, totalLen)

    if (proto === PROTO_UDP && body.length >= 8) {
      const udv = new DataView(body.buffer, body.byteOffset, body.byteLength)
      const srcPort = udv.getUint16(0)
      const dstPort = udv.getUint16(2)
      const udpLen = udv.getUint16(4)
      if (udpLen < 8 || udpLen > body.length) return
      const handlers = this.udpSockets.get(dstPort)
      if (!handlers?.size) return
      const payload = body.subarray(8, udpLen)
      for (const h of handlers) {
        try {
          h(srcIp, srcPort, payload)
        } catch {
          /* Isolate listener errors. */
        }
      }
    } else if (proto === PROTO_TCP && body.length >= 20) {
      const tdv = new DataView(body.buffer, body.byteOffset, body.byteLength)
      const srcPort = tdv.getUint16(0)
      const dstPort = tdv.getUint16(2)
      const conn = this.tcpConns.get(this.tcpKey(dstPort, srcIp, srcPort))
      if (conn) {
        conn.handleSegment(body)
      } else {
        // Politely RST stale/unknown non-RST segments so closed peers stop retransmitting over the exit
        const flags = body[13]
        if ((flags & TCP_RST) === 0) {
          const rstSeq = (flags & TCP_ACK) !== 0 ? tdv.getUint32(8) : 0
          const dataOffset = ((body[12] >> 4) & 0x0f) * 4
          const segPayloadLen = Math.max(0, body.length - dataOffset)
          const ackVal =
            (tdv.getUint32(4) + segPayloadLen + ((flags & (TCP_SYN | TCP_FIN)) ? 1 : 0)) >>> 0
          const rstFlags = (flags & TCP_ACK) !== 0 ? TCP_RST : TCP_RST | TCP_ACK
          const rst = new Uint8Array(20)
          const rdv = new DataView(rst.buffer)
          rdv.setUint16(0, dstPort)
          rdv.setUint16(2, srcPort)
          rdv.setUint32(4, rstSeq >>> 0)
          rdv.setUint32(8, (rstFlags & TCP_ACK) !== 0 ? ackVal : 0)
          rst[12] = 0x50
          rst[13] = rstFlags
          rdv.setUint16(16, transportChecksum(this.localIp, srcIp, PROTO_TCP, rst))
          void this.sendIpv4(srcIp, PROTO_TCP, rst)
        }
      }
    }
  }

  dispose(): void {
    if (this.disposed) return
    this.disposed = true
    if (this.timer) {
      clearInterval(this.timer)
      this.timer = null
    }
    this.unsubPacket()
    for (const conn of [...this.tcpConns.values()]) {
      conn.close()
    }
    this.tcpConns.clear()
    this.udpSockets.clear()
  }
}
