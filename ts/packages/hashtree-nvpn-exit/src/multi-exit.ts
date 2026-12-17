/**
 * Multi-exit resilient transport pool & automatic privacy-preserving exit selection:
 * - Runs multiple concurrent Nostr VPN exit tunnels (each with its own fresh ephemeral
 *   FIPS identity — never the user's public Nostr identity).
 * - Distributes TCP peer connections across healthy exits with automatic failover.
 * - Multiplexes UDP sockets across multiple independent exit NAT endpoints while keeping
 *   each (dstIp, dstPort) pinned to a healthy exit so BEP 15 tracker connection IDs stay valid
 *   and DHT/trackers benefit from multiple UDP destinations simultaneously.
 * - Ranks offers automatically using price safety cap + read-only `vpn.exit` peer ratings
 *   (kind 7368, verified signatures, ignoring self-reviews) + local failure cooldowns.
 */
import { verifyEvent, type Event } from 'nostr-tools/pure'
import { ipKey, NetStack, type TcpSocket, type UdpSocket } from './net-stack.js'
import type { ExitTunnelStats, IpPacketTunnel, PaidExitOffer } from './nvpn-exit.js'
import { normalizeMintUrl } from './spilman.js'
import type { LocalExitHealthRecord, MintRetryRecord } from './spilman-store.js'

export const RATING_FACT_KIND = 7_368
export const EXIT_RATING_SCOPE = 'vpn.exit'
export const AUTO_EXIT_MAX_PRICE_MSAT_PER_GB = 100_000 // 100 sat/GB safety ceiling
export const DEFAULT_AUTO_MULTI_EXITS = 2
const EXIT_RATING_MAX_AGE_SECS = 30 * 24 * 60 * 60
const MAX_FUTURE_SKEW_SECS = 5 * 60
const LEG_COOLDOWN_MS = 90_000

export interface NetTransport {
  connectTcp(
    remoteIp: Uint8Array,
    remotePort: number,
    timeoutMs?: number,
    signal?: AbortSignal,
  ): Promise<TcpSocket>
  createUdpSocket(): UdpSocket
  resolveA(hostname: string, signal?: AbortSignal): Promise<Uint8Array[]>
  httpRequestOverTcp(
    urlStr: string,
    opts?: {
      signal?: AbortSignal
      timeoutMs?: number
      headers?: Record<string, string>
      maxBytes?: number
      maxRedirects?: number
    },
  ): Promise<{ status: number; headers: Record<string, string>; body: Uint8Array }>
  httpGetOverTcp(urlStr: string, signal?: AbortSignal, timeoutMs?: number): Promise<Uint8Array>
  dispose(): void
}

export interface ExitRatingSummary {
  score: number // -100 .. +100 average across distinct raters
  authors: number
  updatedAt: number
}

/**
 * Parse and aggregate verified read-only `kind: 7368` (`vpn.exit`) peer ratings.
 * Never trusts self-reviews (`event.pubkey === subject`) or expired/future-skewed events.
 * When `trustedAuthors` is provided (root + direct follows), admits only those authors
 * to prevent Sybil voting on public relays (`nostr-vpn::exit_rating_scores` parity).
 */
export function aggregateExitRatings(
  events: readonly Event[],
  nowSec = Math.floor(Date.now() / 1000),
  mutedPubkeys?: ReadonlySet<string>,
  trustedAuthors?: ReadonlySet<string>,
): Map<string, ExitRatingSummary> {
  const latest = new Map<string, { score: number; createdAt: number; id: string; subject: string }>()

  for (const ev of events) {
    if (ev.kind !== RATING_FACT_KIND) continue
    if (ev.created_at > nowSec + MAX_FUTURE_SKEW_SECS) continue
    if (nowSec - ev.created_at > EXIT_RATING_MAX_AGE_SECS) continue
    const author = ev.pubkey.toLowerCase()
    if (mutedPubkeys?.has(author)) continue
    if (trustedAuthors && trustedAuthors.size > 0 && !trustedAuthors.has(author)) continue

    const getTag = (k: string) => ev.tags.find((t) => t[0] === k)?.[1]?.trim() ?? ''
    const scope = getTag('scope') || getTag('s')
    if (scope !== EXIT_RATING_SCOPE) continue

    const subject = (getTag('p') || getTag('subject')).toLowerCase()
    if (!/^[0-9a-f]{64}$/.test(subject) || subject === author) continue // ignore self-reviews

    const rawRating = Number(getTag('rating') || getTag('score') || getTag('v'))
    if (!Number.isFinite(rawRating)) continue
    const score = Math.max(-100, Math.min(100, Math.round(rawRating)))

    try {
      if (!verifyEvent(ev)) continue
    } catch {
      continue
    }

    const pairKey = `${author}:${subject}`
    const prev = latest.get(pairKey)
    if (!prev || ev.created_at > prev.createdAt || (ev.created_at === prev.createdAt && ev.id < prev.id)) {
      latest.set(pairKey, { score, createdAt: ev.created_at, id: ev.id, subject })
    }
  }

  const acc = new Map<string, { total: number; count: number; updatedAt: number }>()
  for (const item of latest.values()) {
    if (item.score === 0) continue // neutral withdrawal does not dilute score
    const cur = acc.get(item.subject) ?? { total: 0, count: 0, updatedAt: 0 }
    cur.total += item.score
    cur.count += 1
    if (item.createdAt > cur.updatedAt) cur.updatedAt = item.createdAt
    acc.set(item.subject, cur)
  }

  const out = new Map<string, ExitRatingSummary>()
  for (const [subject, entry] of acc) {
    out.set(subject, {
      score: Math.round(entry.total / entry.count),
      authors: entry.count,
      updatedAt: entry.updatedAt,
    })
  }
  return out
}

export interface RankExitOptions {
  preferredSeller?: string
  preferredSellers?: readonly string[]
  /** Seller pubkeys that already have an open, unexpired Spilman channel (ranked ahead in auto mode). */
  openChannelSellers?: ReadonlySet<string>
  /** Optional funded mint URLs held in the user's wallet (ranked ahead in auto mode). */
  preferredMints?: readonly string[]
  /** Persisted local exit probe/connection health (known-usable > untested > known-failed). */
  localHealth?: ReadonlyMap<string, LocalExitHealthRecord>
  /** Mints currently in failure backoff cooldown (demoted for new channel opens, never for open channels). */
  coolingDownMints?: ReadonlyMap<string, MintRetryRecord>
  ratings?: ReadonlyMap<string, ExitRatingSummary>
  failedSellers?: ReadonlyMap<string, number> // sellerPubkey -> failedAtMs
  maxAutoPriceMsatPerGb?: number
  nowMs?: number
}

/**
 * Automatically rank candidate exit offers for zero-friction selection & multi-exit diversity:
 * 1. Explicit user-selected sellers first (if set and present)
 * 2. Healthy (not in failure cooldown) ahead of recently failed exits
 * 3. Non-negative peer rating ahead of negatively rated exits
 * 4. Higher peer rating tier, then lower price, then fresher announcement
 * 5. Secondary picks prefer distinct countries for geographic & UDP/NAT diversity
 */
export function rankAutomaticExitOffers(
  offers: readonly PaidExitOffer[],
  options: RankExitOptions = {},
): PaidExitOffer[] {
  const nowMs = options.nowMs ?? Date.now()
  const maxPrice = options.maxAutoPriceMsatPerGb ?? AUTO_EXIT_MAX_PRICE_MSAT_PER_GB
  const preferredSet = new Set<string>()
  if (options.preferredSeller?.trim()) preferredSet.add(options.preferredSeller.trim().toLowerCase())
  if (options.preferredSellers) {
    for (const s of options.preferredSellers) {
      const clean = s.trim().toLowerCase()
      if (clean) preferredSet.add(clean)
    }
  }
  const matchesPreferred = (o: PaidExitOffer): boolean =>
    preferredSet.size > 0 &&
    (preferredSet.has(o.sellerPubkey.toLowerCase()) || preferredSet.has(o.sellerNpub.toLowerCase()))

  const eligible = offers.filter((o) => {
    if (matchesPreferred(o)) return true
    return o.priceMsatPerGb > 0 && o.priceMsatPerGb <= maxPrice
  })
  const pool = eligible.length > 0 ? eligible : [...offers]

  const preferredMintSet = new Set<string>()
  if (options.preferredMints) {
    for (const m of options.preferredMints) {
      const clean = normalizeMintUrl(m)
      if (clean) preferredMintSet.add(clean)
    }
  }
  const acceptsPreferredMint = (o: PaidExitOffer): boolean =>
    preferredMintSet.size > 0 && o.mints.some((m) => preferredMintSet.has(normalizeMintUrl(m)))

  const hasOpenChannel = (o: PaidExitOffer): boolean =>
    Boolean(options.openChannelSellers?.has(o.sellerPubkey.toLowerCase()))

  const nowSec = Math.floor(nowMs / 1000)
  const mintIsCoolingDown = (mintUrl: string): boolean => {
    const rec = options.coolingDownMints?.get(normalizeMintUrl(mintUrl))
    return Boolean(rec && rec.consecutiveFailures > 0 && rec.retryAtUnix > nowSec)
  }
  const hasPayableMint = (o: PaidExitOffer): boolean => {
    if (hasOpenChannel(o)) return true
    if (!options.coolingDownMints?.size) return true
    if (preferredMintSet.size > 0) {
      const fundedMints = o.mints.filter((m) => preferredMintSet.has(normalizeMintUrl(m)))
      if (fundedMints.length > 0) return fundedMints.some((m) => !mintIsCoolingDown(m))
    }
    return o.mints.some((m) => !mintIsCoolingDown(m))
  }

  const isCoolingDown = (seller: string): boolean => {
    const failedAt = options.failedSellers?.get(seller.toLowerCase())
    return failedAt !== undefined && nowMs - failedAt < LEG_COOLDOWN_MS
  }

  // Local health tier (`nostr-vpn` parity): 2 = known-usable, 1 = untested, 0 = known-failed.
  // A locally known-failed exit is never rescued by a remote vote or cheaper price.
  const localHealthTier = (seller: string): number => {
    const h = options.localHealth?.get(seller.toLowerCase())
    if (!h) return 1
    return h.usable ? 2 : 0
  }
  const localLatencyMs = (seller: string): number =>
    options.localHealth?.get(seller.toLowerCase())?.latencyMs ?? Number.MAX_SAFE_INTEGER

  const ratingScore = (seller: string): number => options.ratings?.get(seller.toLowerCase())?.score ?? 0

  const sorted = [...pool].sort((a, b) => {
    if (preferredSet.size > 0) {
      const aPref = matchesPreferred(a)
      const bPref = matchesPreferred(b)
      if (aPref !== bPref) return aPref ? -1 : 1
    }
    const aCool = isCoolingDown(a.sellerPubkey)
    const bCool = isCoolingDown(b.sellerPubkey)
    if (aCool !== bCool) return aCool ? 1 : -1

    if (options.openChannelSellers?.size) {
      const aOpen = hasOpenChannel(a)
      const bOpen = hasOpenChannel(b)
      if (aOpen !== bOpen) return aOpen ? -1 : 1
    }

    if (options.coolingDownMints?.size) {
      const aPayable = hasPayableMint(a)
      const bPayable = hasPayableMint(b)
      if (aPayable !== bPayable) return aPayable ? -1 : 1
    }

    if (preferredMintSet.size > 0) {
      const aMint = acceptsPreferredMint(a)
      const bMint = acceptsPreferredMint(b)
      if (aMint !== bMint) return aMint ? -1 : 1
    }

    if (options.localHealth?.size) {
      const aHealth = localHealthTier(a.sellerPubkey)
      const bHealth = localHealthTier(b.sellerPubkey)
      if (aHealth !== bHealth) return bHealth - aHealth
    }

    const aRate = ratingScore(a.sellerPubkey)
    const bRate = ratingScore(b.sellerPubkey)
    const aBad = aRate < 0
    const bBad = bRate < 0
    if (aBad !== bBad) return aBad ? 1 : -1
    if (aRate !== bRate) return bRate - aRate

    if (options.localHealth?.size) {
      const aLat = localLatencyMs(a.sellerPubkey)
      const bLat = localLatencyMs(b.sellerPubkey)
      if (aLat !== bLat) return aLat - bLat
    }

    if (a.priceMsatPerGb !== b.priceMsatPerGb) return a.priceMsatPerGb - b.priceMsatPerGb
    return b.createdAt - a.createdAt
  })

  if (sorted.length <= 2) return sorted

  // Diversify the top secondary choice by preferring a distinct country when reasonably priced
  // (never promoting a non-selected exit ahead of manually selected exits, an un-opened exit ahead
  // of a second preserved open channel, a failed exit ahead of a healthy one, or an incompatible mint
  // ahead of a wallet-funded mint).
  const first = sorted[0]
  const second = sorted[1]
  if (hasOpenChannel(second)) return sorted
  const firstPreferred = matchesPreferred(first)
  const firstHasMint = acceptsPreferredMint(first)
  const distinctCountryIdx = sorted.findIndex(
    (o, idx) =>
      idx > 0 &&
      (!firstPreferred || matchesPreferred(o)) &&
      (!firstHasMint || acceptsPreferredMint(o)) &&
      hasPayableMint(o) &&
      localHealthTier(o.sellerPubkey) > 0 &&
      o.sellerPubkey !== first.sellerPubkey &&
      Boolean(o.country) &&
      o.country !== first.country &&
      !isCoolingDown(o.sellerPubkey) &&
      ratingScore(o.sellerPubkey) >= 0 &&
      o.priceMsatPerGb <= Math.max(first.priceMsatPerGb * 2, 20_000),
  )
  if (distinctCountryIdx > 1) {
    const [picked] = sorted.splice(distinctCountryIdx, 1)
    sorted.splice(1, 0, picked)
  }
  return sorted
}

interface ExitLeg {
  id: string
  offer: PaidExitOffer
  tunnel: IpPacketTunnel
  net: NetStack
  lastRxPackets: number
  failures: number
  activeTcp: number
  disposed: boolean
}

/**
 * Multi-exit network stack combining 1..N concurrent `IpPacketTunnel` + `NetStack` legs.
 * Implements `NetTransport` transparently for `ExitBitTorrentEngine` and `KademliaLookup`.
 */
export class MultiExitNetStack implements NetTransport {
  private readonly legs: ExitLeg[] = []
  private readonly udpMuxes = new Set<MultiExitUdpSocket>()
  private rrCursor = 0
  private disposed = false

  constructor(initial: ReadonlyArray<{ tunnel: IpPacketTunnel; offer: PaidExitOffer; net?: NetStack }> = []) {
    for (const item of initial) {
      this.addExit(item.tunnel, item.offer, item.net)
    }
  }

  get activeCount(): number {
    return this.getUsableLegs().length
  }

  get totalCount(): number {
    return this.legs.length
  }

  addExit(tunnel: IpPacketTunnel, offer: PaidExitOffer, existingNet?: NetStack): string {
    if (this.disposed) {
      existingNet?.dispose()
      void tunnel.close().catch(() => {})
      return ''
    }
    const id = `${offer.sellerPubkey}:${offer.offerId}`
    const existing = this.legs.find((l) => l.id === id)
    if (existing) return existing.id

    const leg: ExitLeg = {
      id,
      offer,
      tunnel,
      net: existingNet ?? new NetStack(tunnel),
      lastRxPackets: tunnel.getStats().rxPackets,
      failures: 0,
      activeTcp: 0,
      disposed: false,
    }
    this.legs.push(leg)
    for (const mux of this.udpMuxes) {
      mux.attachLeg(leg)
    }
    return id
  }

  async removeExit(id: string): Promise<void> {
    const idx = this.legs.findIndex((l) => l.id === id)
    if (idx < 0) return
    const [leg] = this.legs.splice(idx, 1)
    leg.disposed = true
    for (const mux of this.udpMuxes) {
      mux.detachLeg(id)
    }
    leg.net.dispose()
    await leg.tunnel.close().catch(() => {})
  }

  /**
   * Atomically installs `tunnel` in place of `oldId` (for seamless proactive renewal on the same
   * seller/offer without dropping UDP mux pins or failing on duplicate leg ID), then closes `oldId`.
   */
  async replaceExit(oldId: string, tunnel: IpPacketTunnel, offer: PaidExitOffer): Promise<string> {
    if (this.disposed) {
      await tunnel.close({ cooperativeClose: false }).catch(() => {})
      return ''
    }
    const oldIdx = this.legs.findIndex((l) => l.id === oldId)
    const oldLeg = oldIdx >= 0 ? this.legs.splice(oldIdx, 1)[0] : null
    if (oldLeg) {
      oldLeg.disposed = true
      for (const mux of this.udpMuxes) {
        mux.detachLeg(oldLeg.id)
      }
    }
    const newId = this.addExit(tunnel, offer)
    if (oldLeg) {
      oldLeg.net.dispose()
      await oldLeg.tunnel.close({ cooperativeClose: true }).catch(() => {})
    }
    return newId
  }

  getUsableLegs(): ExitLeg[] {
    const connected: ExitLeg[] = []
    for (const l of this.legs) {
      if (l.disposed) continue
      const st = l.tunnel.getStats()
      if (!st.connected) continue
      // Any new inbound packet proves the exit tunnel itself is alive, so timeouts
      // against firewalled BitTorrent peers never wrongly demote a healthy exit.
      if (st.rxPackets > l.lastRxPackets) {
        l.lastRxPackets = st.rxPackets
        l.failures = 0
      }
      connected.push(l)
    }
    if (!connected.length) return []
    const healthy = connected.filter((l) => l.failures < 3)
    return healthy.length > 0 ? healthy : connected
  }

  pickLeg(excludeId?: string): ExitLeg | null {
    const pool = this.getUsableLegs().filter((l) => l.id !== excludeId)
    if (!pool.length) return null
    if (pool.length === 1) return pool[0]
    // Sort by (failures, activeTcp) and break ties with rotating cursor for balanced fan-out
    const start = this.rrCursor++ % pool.length
    let best = pool[start]
    for (let i = 1; i < pool.length; i++) {
      const cand = pool[(start + i) % pool.length]
      if (
        cand.failures < best.failures ||
        (cand.failures === best.failures && cand.activeTcp < best.activeTcp)
      ) {
        best = cand
      }
    }
    return best
  }

  async connectTcp(
    remoteIp: Uint8Array,
    remotePort: number,
    timeoutMs = 7_000,
    signal?: AbortSignal,
  ): Promise<TcpSocket> {
    const primary = this.pickLeg()
    if (!primary) throw new Error('No connected exit tunnel available')

    const tryDial = async (leg: ExitLeg, budgetMs: number): Promise<TcpSocket> => {
      leg.activeTcp += 1
      try {
        const sock = await leg.net.connectTcp(remoteIp, remotePort, budgetMs, signal)
        leg.failures = 0
        sock.onClose(() => {
          leg.activeTcp = Math.max(0, leg.activeTcp - 1)
        })
        return sock
      } catch (err) {
        leg.activeTcp = Math.max(0, leg.activeTcp - 1)
        leg.failures += 1
        throw err
      }
    }

    const isRemoteReset = (err: unknown): boolean =>
      err instanceof Error && /reset by peer/i.test(err.message)

    try {
      return await tryDial(primary, timeoutMs)
    } catch (firstErr) {
      if (signal?.aborted || this.disposed) throw firstErr
      // An active TCP RST from the remote host proves this exit leg routed both ways;
      // don't penalize the exit or waste a second dial to the same closed port.
      if (isRemoteReset(firstErr)) {
        primary.failures = 0
        throw firstErr
      }
      const backup = this.pickLeg(primary.id)
      if (!backup) throw firstErr
      return tryDial(backup, Math.max(2_500, Math.round(timeoutMs * 0.8)))
    }
  }

  createUdpSocket(): UdpSocket {
    const mux = new MultiExitUdpSocket(this)
    this.udpMuxes.add(mux)
    for (const leg of this.legs) {
      if (!leg.disposed) mux.attachLeg(leg)
    }
    return mux
  }

  unregisterUdpMux(mux: MultiExitUdpSocket): void {
    this.udpMuxes.delete(mux)
  }

  async resolveA(hostname: string, signal?: AbortSignal): Promise<Uint8Array[]> {
    const candidates = this.getUsableLegs()
    if (!candidates.length) throw new Error('No connected exit tunnel available')
    let lastErr: unknown = new Error(`DNS lookup failed for ${hostname}`)
    for (const leg of candidates) {
      if (signal?.aborted || this.disposed) throw lastErr
      try {
        const ips = await leg.net.resolveA(hostname, signal)
        if (ips.length) {
          leg.failures = 0
          return ips
        }
      } catch (err) {
        leg.failures += 1
        lastErr = err
      }
    }
    throw lastErr
  }

  async httpRequestOverTcp(
    urlStr: string,
    opts?: {
      signal?: AbortSignal
      timeoutMs?: number
      headers?: Record<string, string>
      maxBytes?: number
      maxRedirects?: number
    },
  ): Promise<{ status: number; headers: Record<string, string>; body: Uint8Array }> {
    const primary = this.pickLeg()
    if (!primary) throw new Error('No connected exit tunnel available')
    try {
      const res = await primary.net.httpRequestOverTcp(urlStr, opts)
      primary.failures = 0
      return res
    } catch (firstErr) {
      if (opts?.signal?.aborted || this.disposed) throw firstErr
      primary.failures += 1
      const backup = this.pickLeg(primary.id)
      if (!backup) throw firstErr
      const res = await backup.net.httpRequestOverTcp(urlStr, opts)
      backup.failures = 0
      return res
    }
  }

  async httpGetOverTcp(urlStr: string, signal?: AbortSignal, timeoutMs = 8_000): Promise<Uint8Array> {
    const res = await this.httpRequestOverTcp(urlStr, { signal, timeoutMs })
    if (res.status < 200 || res.status >= 300) {
      throw new Error(`HTTP tracker returned status ${res.status}`)
    }
    return res.body
  }

  getAggregatedStats(): ExitTunnelStats | null {
    const live = this.legs.filter((l) => !l.disposed)
    if (!live.length) return null
    let txBytes = 0
    let rxBytes = 0
    let txPackets = 0
    let rxPackets = 0
    let paidSat = 0
    let capacitySat = 0
    let anyConnected = false
    const countries = new Set<string>()
    let minPrice = Number.POSITIVE_INFINITY

    for (const leg of live) {
      const st = leg.tunnel.getStats()
      if (st.connected) anyConnected = true
      txBytes += st.txBytes
      rxBytes += st.rxBytes
      txPackets += st.txPackets
      rxPackets += st.rxPackets
      paidSat += st.paidSat
      capacitySat += st.capacitySat
      if (st.country) countries.add(st.country)
      if (st.priceMsatPerGb > 0 && st.priceMsatPerGb < minPrice) minPrice = st.priceMsatPerGb
    }

    const first = live[0].tunnel.getStats()
    const countryLabel =
      countries.size > 1
        ? [...countries].slice(0, 3).join(' + ')
        : countries.size === 1
          ? [...countries][0]
          : live.length > 1
            ? `${live.length} exits`
            : first.country

    return {
      connected: anyConnected,
      sellerPubkey: first.sellerPubkey,
      sellerNpub: first.sellerNpub,
      offerId: live.length > 1 ? `${live.length} exits` : first.offerId,
      country: countryLabel,
      localIp: first.localIp,
      txBytes,
      rxBytes,
      txPackets,
      rxPackets,
      paidSat,
      capacitySat,
      priceMsatPerGb: Number.isFinite(minPrice) ? minPrice : first.priceMsatPerGb,
      exitCount: live.length,
    }
  }

  dispose(): void {
    if (this.disposed) return
    this.disposed = true
    for (const mux of [...this.udpMuxes]) mux.close()
    this.udpMuxes.clear()
    for (const leg of this.legs) {
      leg.disposed = true
      leg.net.dispose()
    }
  }

  hasLeg(id: string): boolean {
    return this.legs.some((l) => !l.disposed && l.id === id)
  }

  async closeAll(options?: { cooperativeClose?: boolean }): Promise<void> {
    this.dispose()
    const closers = this.legs.splice(0).map((l) => l.tunnel.close(options).catch(() => {}))
    await Promise.allSettled(closers)
  }
}

/**
 * Virtual UDP socket multiplexed over all active exits in a `MultiExitNetStack`.
 * Pins each `(dstIp, dstPort)` destination consistently to a healthy exit leg so
 * stateful UDP protocols (BEP 15 tracker `connection_id`, DHT transactions) see a
 * stable external IP per destination while spreading different destinations across exits!
 */
class MultiExitUdpSocket implements UdpSocket {
  readonly localPort: number
  private readonly pool: MultiExitNetStack
  private readonly socketsByLeg = new Map<string, { sock: UdpSocket; unsub: () => void }>()
  private readonly destPin = new Map<string, string>() // "ipKey:port" -> legId
  private destRr = 0
  private readonly handlers = new Set<(srcIp: Uint8Array, srcPort: number, payload: Uint8Array) => void>()
  private closed = false

  constructor(pool: MultiExitNetStack) {
    this.pool = pool
    this.localPort = 40_000 + Math.floor(Math.random() * 20_000)
  }

  attachLeg(leg: ExitLeg): void {
    if (this.closed || this.socketsByLeg.has(leg.id)) return
    const sock = leg.net.createUdpSocket()
    const unsub = sock.onMessage((srcIp, srcPort, payload) => {
      leg.failures = 0
      for (const h of this.handlers) {
        try {
          h(srcIp, srcPort, payload)
        } catch {
          /* Isolate listener errors. */
        }
      }
    })
    this.socketsByLeg.set(leg.id, { sock, unsub })
  }

  detachLeg(legId: string): void {
    const entry = this.socketsByLeg.get(legId)
    if (!entry) return
    entry.unsub()
    entry.sock.close()
    this.socketsByLeg.delete(legId)
    for (const [dest, pinned] of this.destPin) {
      if (pinned === legId) this.destPin.delete(dest)
    }
  }

  async send(dstIp: Uint8Array, dstPort: number, payload: Uint8Array): Promise<void> {
    if (this.closed) return
    const usable = this.pool.getUsableLegs()
    if (!usable.length) return

    const destKey = `${ipKey(dstIp)}:${dstPort}`
    let pinnedId = this.destPin.get(destKey)
    let leg = pinnedId ? usable.find((l) => l.id === pinnedId) : undefined

    if (!leg) {
      // Spread distinct UDP destinations evenly across all active exits while pinning each destination
      leg = usable[this.destRr++ % usable.length]
      if (this.destPin.size > 1024) {
        const oldest = this.destPin.keys().next().value
        if (oldest !== undefined) this.destPin.delete(oldest)
      }
      this.destPin.set(destKey, leg.id)
    }

    let bound = this.socketsByLeg.get(leg.id)
    if (!bound) {
      this.attachLeg(leg)
      bound = this.socketsByLeg.get(leg.id)
    }
    if (!bound) return
    await bound.sock.send(dstIp, dstPort, payload)
  }

  onMessage(handler: (srcIp: Uint8Array, srcPort: number, payload: Uint8Array) => void): () => void {
    this.handlers.add(handler)
    return () => this.handlers.delete(handler)
  }

  close(): void {
    if (this.closed) return
    this.closed = true
    for (const entry of this.socketsByLeg.values()) {
      entry.unsub()
      entry.sock.close()
    }
    this.socketsByLeg.clear()
    this.destPin.clear()
    this.handlers.clear()
    this.pool.unregisterUdpMux(this)
  }
}
