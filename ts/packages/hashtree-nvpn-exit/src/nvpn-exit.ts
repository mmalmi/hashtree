import { FipsNode, generateIdentity, identityFromSecretKey, toHex } from '@fips/core'
import { FipsTcpEndpoint, MarkerStatus, State } from '@fips/tcp'
import { WebSocketTransport } from '@fips/transport-websocket'
import { sha256 } from '@noble/hashes/sha2.js'
import { bytesToHex, hexToBytes } from '@noble/hashes/utils.js'
import { nip19 } from 'nostr-tools'
import type { Filter } from 'nostr-tools/filter'
import { SimplePool } from 'nostr-tools/pool'
import { verifyEvent, type Event } from 'nostr-tools/pure'
import {
  aggregateExitRatings,
  rankAutomaticExitOffers,
  RATING_FACT_KIND,
  type ExitRatingSummary,
} from './multi-exit.js'
import {
  decodeCashuToken,
  encodeCashuToken,
  fetchMintActiveSatKeyset,
  normalizeMintUrl,
  openSpilmanChannel,
  reclaimSpilmanSenderChange,
  refundExpiredSpilmanChannel,
  restoreSpilmanChannel,
  type CashuProof,
  type MintKeysetInfo,
  type OpenedSpilmanChannel,
  type SpilmanReclaimRecord,
} from './spilman.js'
import {
  channelNeedsRenewal,
  channelRoutingExpiresAtUnix,
  clearMintRetry,
  deferMintRetry,
  findReusableSpilmanChannel,
  getMintRetryAtUnix,
  readStoredSpilmanChannels,
  recordExitHealthFailure,
  recordExitHealthSuccess,
  removeStoredSpilmanChannel,
  upsertStoredSpilmanChannel,
  type AcceptedChannelTerms,
} from './spilman-store.js'

export const DEFAULT_EXIT_RELAYS = [
  'wss://temp.iris.to',
  'wss://vault.iris.to',
  'wss://nos.lol',
  'wss://relay.damus.io',
  'wss://relay.primal.net',
  'wss://relay.ditto.pub',
] as const

export const DEFAULT_FIPS_SEEDS = [
  'wss://fips2.iris.to/fips',
  'wss://fips1.iris.to/fips',
] as const

function readStoredReclaims(): SpilmanReclaimRecord[] {
  return readStoredSpilmanChannels()
}

function upsertStoredReclaim(record: SpilmanReclaimRecord): void {
  upsertStoredSpilmanChannel(record)
}

function removeStoredReclaim(channelId: string): void {
  removeStoredSpilmanChannel(channelId)
}

let reclaimRunning = false

/**
 * Attempts to reclaim unspent Spilman change (from cooperatively closed channels via NUT-09
 * restore) or refund expired unsettled channels back into the caller's wallet/token store.
 */
export async function reclaimPendingSpilmanChannels(
  deliverToken: (token: string, amountSat: number, mintUrl: string) => Promise<void> | void,
  signalOrOpts?: AbortSignal | { signal?: AbortSignal; minCloseAgeSec?: number },
): Promise<number> {
  const signal =
    signalOrOpts && 'aborted' in signalOrOpts
      ? signalOrOpts
      : signalOrOpts?.signal
  const minCloseAgeSec =
    signalOrOpts && !('aborted' in signalOrOpts) && typeof signalOrOpts.minCloseAgeSec === 'number'
      ? signalOrOpts.minCloseAgeSec
      : 5
  if (reclaimRunning) return 0
  const list = readStoredReclaims()
  if (!list.length) return 0
  reclaimRunning = true
  let totalReclaimed = 0
  const nowSec = Math.floor(Date.now() / 1000)
  try {
    for (const rec of list) {
      if (signal?.aborted) break
      const isClosed = typeof rec.closedAt === 'number' && rec.closedAt > 0
      const routingCutoff = channelRoutingExpiresAtUnix(rec)
      const isPastCollectionCutoff = routingCutoff > 0 && nowSec >= routingCutoff
      const isExpired = nowSec > rec.expiryTimestamp
      if (!isClosed && !isPastCollectionCutoff && !isExpired) continue
      // Give seller a brief settle window after cooperative_close before polling mint /v1/restore
      if (isClosed && !isExpired && !isPastCollectionCutoff && nowSec - (rec.closedAt ?? 0) < minCloseAgeSec) {
        continue
      }
      // Honor durable per-mint retry/poll cooldown so background sweeps never hammer a mint (e.g. Minibits).
      if (getMintRetryAtUnix(rec.mintUrl) > nowSec) continue

      try {
        const res = await reclaimSpilmanSenderChange(rec, { signal })
        if (res.status === 'reclaimed' && res.token && res.amountSat > 0) {
          clearMintRetry(rec.mintUrl, nowSec)
          await deliverToken(res.token, res.amountSat, rec.mintUrl)
          totalReclaimed += res.amountSat
          removeStoredReclaim(rec.channelId)
          continue
        }
        if (res.status === 'nothing-to-reclaim' || res.status === 'already-spent') {
          clearMintRetry(rec.mintUrl, nowSec)
          removeStoredReclaim(rec.channelId)
          continue
        }
        if (isExpired) {
          const refunded = await refundExpiredSpilmanChannel(rec, { signal })
          if (refunded.status === 'reclaimed' && refunded.token && refunded.amountSat > 0) {
            clearMintRetry(rec.mintUrl, nowSec)
            await deliverToken(refunded.token, refunded.amountSat, rec.mintUrl)
            totalReclaimed += refunded.amountSat
            removeStoredReclaim(rec.channelId)
          } else if (refunded.status === 'already-spent' || refunded.status === 'nothing-to-reclaim') {
            clearMintRetry(rec.mintUrl, nowSec)
            removeStoredReclaim(rec.channelId)
          } else if (nowSec - rec.expiryTimestamp > 7 * 86_400) {
            // Prune very old unrecoverable records after 7 days past expiry
            removeStoredReclaim(rec.channelId)
          } else {
            deferMintRetry(rec.mintUrl, { nowSec })
          }
        } else {
          // Routine unsettled poll: wait 60s before polling this mint again (`nostr-vpn` parity).
          deferMintRetry(rec.mintUrl, { nowSec })
        }
      } catch (err) {
        deferMintRetry(rec.mintUrl, {
          error: err instanceof Error ? err.message : 'Mint reclaim error',
          nowSec,
        })
      }
    }
  } finally {
    reclaimRunning = false
  }
  return totalReclaimed
}

export const PAID_ROUTE_OFFER_KIND = 37_196
export const FIPS_STATE_CONTROL_PORT = 7_370
export const DEFAULT_EXIT_MTU = 1220

const UTF8 = new TextEncoder()
const UTF8_DEC = new TextDecoder()
const CTRL_MAGIC = UTF8.encode('NVPN-FIPS-CTRL\0')
const TESTNUT_HOST = 'testnut.cashu.space'

export interface PaidExitOffer {
  offerId: string
  sellerPubkey: string
  sellerNpub: string
  receiverPubkeyHex: string
  version: '4' | '5'
  outputVersion: 1 | 2
  priceMsatPerGb: number
  maxChannelCapacitySat: number
  channelExpirySecs: number
  freeProbeUnits: number
  graceUnits: number
  mints: string[]
  country: string
  networkClass: string
  expiresAt: number
  createdAt: number
}

export interface ExitTunnelStats {
  connected: boolean
  sellerPubkey: string
  sellerNpub: string
  offerId: string
  country: string
  localIp: string
  txBytes: number
  rxBytes: number
  txPackets: number
  rxPackets: number
  paidSat: number
  capacitySat: number
  priceMsatPerGb: number
  exitCount?: number
}

export interface IpPacketTunnel {
  readonly localIp: Uint8Array
  readonly mtu: number
  sendPacket(ipv4: Uint8Array): Promise<void>
  onPacket(handler: (ipv4: Uint8Array) => void): () => void
  getStats(): ExitTunnelStats
  close(options?: { cooperativeClose?: boolean }): Promise<void>
}

export function formatMintHosts(mints: readonly string[], max = 4): string {
  const seen = new Set<string>()
  const hosts: string[] = []
  for (const raw of mints) {
    let host = raw.trim()
    if (!host) continue
    try {
      host = new URL(host).hostname
    } catch {
      /* Keep raw mint string. */
    }
    const key = host.toLowerCase()
    if (seen.has(key)) continue
    seen.add(key)
    hosts.push(host)
    if (hosts.length >= max) break
  }
  if (hosts.length === 0) return 'an accepted mint'
  if (hosts.length === 1) return hosts[0]
  if (hosts.length === 2) return `${hosts[0]} or ${hosts[1]}`
  return `${hosts.slice(0, -1).join(', ')}, or ${hosts[hosts.length - 1]}`
}

export function isPublicMintUrl(url: string): boolean {
  try {
    const u = new URL(url)
    if (u.protocol !== 'https:') return false
    const h = u.hostname.toLowerCase()
    if (h === TESTNUT_HOST) return false
    return h !== 'localhost' && !h.endsWith('.local') && !/^(10\.|127\.|192\.168\.|172\.(1[6-9]|2\d|3[01])\.)/.test(h)
  } catch {
    return false
  }
}

export function parsePaidExitOfferEvent(event: Event, nowSec = Math.floor(Date.now() / 1000)): PaidExitOffer | null {
  if (event.kind !== PAID_ROUTE_OFFER_KIND) return null
  const getTag = (name: string) => event.tags.find((t) => t[0] === name)?.[1]?.trim() ?? ''
  const version = getTag('v')
  if (version !== '4' && version !== '5') return null
  if (getTag('app') !== 'fips/paid-route-offer') return null
  if (getTag('service') !== 'internet_exit') return null
  const ips = event.tags.filter((t) => t[0] === 'ip').map((t) => t[1]?.toLowerCase())
  if (!ips.includes('ipv4')) return null

  const expiration = Number(getTag('expiration') || '0')
  if (expiration > 0 && expiration <= nowSec) return null
  // Ignore stale offers older than 2 hours if no expiration tag
  if (expiration === 0 && nowSec - event.created_at > 7200) return null

  const offerId = getTag('d')
  const receiverPubkeyHex = getTag('receiver_pubkey').toLowerCase()
  if (!offerId || !/^(02|03)[0-9a-f]{64}$/.test(receiverPubkeyHex)) return null

  const mints = event.tags
    .filter((t) => t[0] === 'mint' && typeof t[1] === 'string')
    .map((t) => normalizeMintUrl(t[1]))
    .filter((m) => isPublicMintUrl(m))
  if (!mints.length) return null

  const priceMsatPerGb = Number(getTag('price_msat_per_gb') || '0')
  const maxChannelCapacitySat = Math.max(1, Number(getTag('max_channel_capacity_sat') || '1000'))
  const channelExpirySecs = Math.max(600, Number(getTag('channel_expiry_secs') || '86400'))
  const freeProbeUnits = Number(getTag('free_probe_units') || '0')
  const graceUnits = Number(getTag('grace_units') || '0')
  const country = getTag('country').toUpperCase()
  const networkClass = getTag('network_class').toLowerCase()
  const sellerPubkey = event.pubkey.toLowerCase()
  const sellerNpub = nip19.npubEncode(sellerPubkey)

  return {
    offerId,
    sellerPubkey,
    sellerNpub,
    receiverPubkeyHex,
    version,
    outputVersion: version === '5' ? 2 : 1,
    priceMsatPerGb: Number.isFinite(priceMsatPerGb) ? priceMsatPerGb : 0,
    maxChannelCapacitySat,
    channelExpirySecs,
    freeProbeUnits,
    graceUnits,
    mints,
    country,
    networkClass,
    expiresAt: expiration || event.created_at + 3600,
    createdAt: event.created_at,
  }
}

export interface DiscoveredExitMarket {
  offers: PaidExitOffer[]
  ratings: Map<string, ExitRatingSummary>
}

export interface DiscoverExitMarketOptions {
  relays?: readonly string[]
  trustedAuthors?: ReadonlySet<string>
  mutedPubkeys?: ReadonlySet<string>
  /** Optional custom event query callback (e.g. shared relay pool or FIPS pubsub). */
  queryEvents?: (filters: readonly Filter[], signal: AbortSignal) => Promise<Event[]>
}

async function queryDefaultRelays(
  relays: readonly string[],
  filter: Filter,
  signal: AbortSignal,
  timeoutMs: number,
): Promise<Event[]> {
  if (!relays.length || signal.aborted) return []
  const pool = new SimplePool()
  try {
    const timed = AbortSignal.any([signal, AbortSignal.timeout(timeoutMs)])
    return await new Promise<Event[]>((resolve) => {
      const events: Event[] = []
      let done = false
      const finish = () => {
        if (done) return
        done = true
        try {
          sub.close()
        } catch {
          /* Ignore close errors. */
        }
        resolve(events)
      }
      const sub = pool.subscribeMany([...relays], filter, {
        onevent(ev) {
          events.push(ev)
        },
        oneose() {
          finish()
        },
      })
      timed.addEventListener('abort', finish, { once: true })
    })
  } finally {
    try {
      pool.close([...relays])
    } catch {
      /* Ignore pool cleanup errors. */
    }
  }
}

export async function discoverPaidExitMarket(
  signal: AbortSignal,
  relaysOrOpts?: readonly string[] | DiscoverExitMarketOptions,
  trust?: { trustedAuthors?: ReadonlySet<string>; mutedPubkeys?: ReadonlySet<string> } | null,
): Promise<DiscoveredExitMarket> {
  const opts: DiscoverExitMarketOptions = Array.isArray(relaysOrOpts)
    ? { relays: relaysOrOpts, trustedAuthors: trust?.trustedAuthors, mutedPubkeys: trust?.mutedPubkeys }
    : (relaysOrOpts as DiscoverExitMarketOptions | undefined) ?? {}
  const targetRelays = opts.relays?.length ? [...opts.relays] : [...DEFAULT_EXIT_RELAYS]
  const filters: Filter[] = [
    { kinds: [PAID_ROUTE_OFFER_KIND], limit: 40 },
    { kinds: [RATING_FACT_KIND], '#scope': ['vpn.exit'], limit: 120 },
  ]

  const allEvents: Event[] = []
  const seenIds = new Set<string>()
  const addEvents = (list: readonly Event[]) => {
    for (const ev of list) {
      if (!ev?.id || seenIds.has(ev.id)) continue
      seenIds.add(ev.id)
      allEvents.push(ev)
    }
  }

  if (opts.queryEvents) {
    addEvents(await opts.queryEvents(filters, signal).catch(() => []))
  } else if (targetRelays.length > 0) {
    const [offerEvents, ratingEvents] = await Promise.all([
      queryDefaultRelays(targetRelays, filters[0], signal, 3500).catch(() => []),
      queryDefaultRelays(targetRelays, filters[1], signal, 2500).catch(() => []),
    ])
    addEvents(offerEvents)
    addEvents(ratingEvents)
  }

  const nowSec = Math.floor(Date.now() / 1000)
  const bySeller = new Map<string, PaidExitOffer>()
  for (const ev of allEvents) {
    if (ev.kind !== PAID_ROUTE_OFFER_KIND) continue
    try {
      if (!verifyEvent(ev)) continue
    } catch {
      continue
    }
    const parsed = parsePaidExitOfferEvent(ev, nowSec)
    if (!parsed) continue
    const prev = bySeller.get(parsed.sellerPubkey)
    if (!prev || parsed.createdAt > prev.createdAt) {
      bySeller.set(parsed.sellerPubkey, parsed)
    }
  }

  const ratings = aggregateExitRatings(
    allEvents,
    nowSec,
    opts.mutedPubkeys ?? trust?.mutedPubkeys,
    opts.trustedAuthors ?? trust?.trustedAuthors,
  )
  const offers = rankAutomaticExitOffers([...bySeller.values()], { ratings })
  return { offers, ratings }
}

export async function discoverPaidExitOffers(
  signal: AbortSignal,
  relaysOrOpts?: readonly string[] | DiscoverExitMarketOptions,
): Promise<PaidExitOffer[]> {
  const market = await discoverPaidExitMarket(signal, relaysOrOpts)
  return market.offers
}

function encodeControlFrame(frame: Record<string, unknown>): Uint8Array {
  const body = UTF8.encode(JSON.stringify({ v: 1, frame }))
  const out = new Uint8Array(CTRL_MAGIC.length + body.length)
  out.set(CTRL_MAGIC, 0)
  out.set(body, CTRL_MAGIC.length)
  return out
}

function tryDecodeControlFrame(bytes: Uint8Array): { v?: number; frame?: Record<string, unknown> } | null {
  if (bytes.length <= CTRL_MAGIC.length) return null
  for (let i = 0; i < CTRL_MAGIC.length; i++) {
    if (bytes[i] !== CTRL_MAGIC[i]) return null
  }
  try {
    return JSON.parse(UTF8_DEC.decode(bytes.subarray(CTRL_MAGIC.length))) as {
      v?: number
      frame?: Record<string, unknown>
    }
  } catch {
    return null
  }
}

function concatUint8(chunks: Uint8Array[]): Uint8Array {
  let len = 0
  for (const c of chunks) len += c.length
  const out = new Uint8Array(len)
  let off = 0
  for (const c of chunks) {
    out.set(c, off)
    off += c.length
  }
  return out
}

export interface OpenNostrVpnExitOptions {
  offer: PaidExitOffer
  /** Optional Cashu token (`cashuA...` / `cashuB...`). Takes precedence over wallet funding. */
  cashuToken?: string
  /**
   * Optional wallet funder callback (e.g. `@iris/wallet` `wallet.iris.to` or local Cashu fallback).
   * Called for paid exits when no manual `cashuToken` was pasted.
   */
  fundCashuToken?: (args: {
    offer: PaidExitOffer
    amountSat: number
    /** Hint of how many concurrent exit legs share the wallet budget (default 1). */
    splitLegs?: number
    signal?: AbortSignal
  }) => Promise<string | null>
  /** Hint of how many concurrent exit legs share the wallet budget (default 1). */
  splitLegs?: number
  /** Cap channel capacity (default min(offer.maxChannelCapacitySat, 64)). */
  maxChannelSat?: number
  /** Called immediately after funding swap when a direct cashuToken leaves change (or '' if fully consumed). */
  onChangeToken?: (changeToken: string) => void
  /** Called once when the channel nears/reaches capacity so the pool can seamlessly roll over to a new leg. */
  onNearCapacity?: () => void
  /** Called when unspent Spilman remainder is reclaimed from the mint after cooperative close. */
  onReclaimToken?: (token: string, amountSat: number, mintUrl: string) => Promise<void> | void
  /** Reuse an open, unexpired stored Spilman channel for this exit if available (default true). */
  reuseStoredChannel?: boolean
  seedUrls?: readonly string[]
  signal?: AbortSignal
  onStatus?: (message: string) => void
}

/**
 * Opens an authenticated IPv4 packet tunnel through a live `nostr-vpn` paid exit node
 * over FIPS (`WebSocketTransport` -> `FipsNode(tree)` -> `FipsTcpEndpoint:7370` + `endpointData`).
 * Automatically resumes an existing open, unexpired Spilman channel across page refreshes with
 * zero additional mint calls or sats locked.
 */
export async function openNostrVpnExitTunnel(options: OpenNostrVpnExitOptions): Promise<IpPacketTunnel> {
  const { offer, onStatus } = options
  const signal = options.signal
  signal?.throwIfAborted()

  const reusableRecord =
    options.reuseStoredChannel !== false ? findReusableSpilmanChannel(offer) : null

  let identity = await generateIdentity()
  let resumingChannel: OpenedSpilmanChannel | null = null
  if (reusableRecord) {
    try {
      identity = await identityFromSecretKey(hexToBytes(reusableRecord.senderSecretHex))
      resumingChannel = restoreSpilmanChannel(reusableRecord)
    } catch {
      resumingChannel = null
    }
  }

  const buyerSecretHex = toHex(identity.secretKey)
  const buyerPubkeyXOnly = toHex(identity.publicKey).slice(2)
  const buyerNpub = nip19.npubEncode(buyerPubkeyXOnly)
  const sellerCompressedHex = `02${offer.sellerPubkey}`

  const localIp = new Uint8Array([
    10,
    44,
    20 + (identity.publicKey[1] % 220),
    2 + (identity.publicKey[2] % 250),
  ])
  const buyerTunnelIp = `${localIp[0]}.${localIp[1]}.${localIp[2]}.${localIp[3]}/32`

  // 1) Pre-validate funding inputs locally BEFORE touching FIPS, wallet, or Cashu mint
  let effectiveToken = options.cashuToken?.trim() ?? ''
  if (!resumingChannel && !effectiveToken && !options.fundCashuToken) {
    throw new Error(`Add sats on ${formatMintHosts(offer.mints)} in wallet.iris.to or paste a token.`)
  }
  if (!resumingChannel && effectiveToken) {
    const preDecoded = decodeCashuToken(effectiveToken)
    const preMintNorm = normalizeMintUrl(preDecoded.mintUrl)
    if (!offer.mints.some((m) => normalizeMintUrl(m) === preMintNorm)) {
      throw new Error(`Cashu token mint (${preDecoded.mintUrl}) is not accepted by this exit node`)
    }
  }

  // 2) Connect FIPS node to seeds & open control endpoint on port 7370 FIRST so we never
  // withdraw wallet sats or lock a 24h Spilman channel against an unreachable exit node.
  onStatus?.('Connecting to FIPS mesh…')
  const seedUrls = options.seedUrls?.length ? [...options.seedUrls] : [...DEFAULT_FIPS_SEEDS]
  const wsTransport = new WebSocketTransport({ seedUrls })
  const node = new FipsNode({
    identity,
    transports: [wsTransport],
    forwarding: false,
    routingMode: 'tree',
  })
  let closed = false
  const tcp = new FipsTcpEndpoint(
    {
      registerService: (port, handler) => node.registerService(port, handler),
      sendDatagram: async (args) => {
        if (closed) return
        try {
          await node.sendDatagram(args)
        } catch (err) {
          if (closed) return
          throw err
        }
      },
    },
    FIPS_STATE_CONTROL_PORT,
  )

  const packetHandlers = new Set<(ipv4: Uint8Array) => void>()
  const ackedPaymentIds = new Set<string>()
  const ackedLeaseIds = new Set<string>()
  let txBytes = 0
  let rxBytes = 0
  const priorDeliveredBytes = reusableRecord?.deliveredBytes ?? 0
  const usageStartedAt = reusableRecord?.usageStartedAt ?? Math.floor(Date.now() / 1000)
  const acceptedTerms: AcceptedChannelTerms = reusableRecord?.acceptedTerms ?? {
    priceMsatPerGb: offer.priceMsatPerGb,
    freeProbeUnits: offer.freeProbeUnits,
    graceUnits: offer.graceUnits,
    channelExpirySecs: offer.channelExpirySecs,
  }
  let txPackets = 0
  let rxPackets = 0
  let paidSat = 0
  let paymentInFlight = false
  let nearCapacityFired = false
  let mintUrl = ''
  let expiresUnix = 0
  let leaseId = ''
  let activeChannel: OpenedSpilmanChannel | null = null
  const connectStartedAt = Date.now()

  const persistChannelRecord = (channel: OpenedSpilmanChannel, lastPaid: number, closedAt?: number) => {
    const base = channel.toReclaimRecord(lastPaid, closedAt)
    upsertStoredReclaim({
      ...base,
      sellerPubkey: offer.sellerPubkey,
      sellerNpub: offer.sellerNpub,
      offerId: offer.offerId,
      country: offer.country,
      priceMsatPerGb: acceptedTerms.priceMsatPerGb,
      acceptedTerms,
      leaseId,
      deliveredBytes: priorDeliveredBytes + txBytes + rxBytes,
      usageStartedAt,
      updatedAt: Date.now(),
    })
  }

  let tcpPollInFlight: Promise<void> | null = null
  const pollTcpSerialized = (now: number): Promise<void> => {
    if (tcpPollInFlight) return tcpPollInFlight
    tcpPollInFlight = tcp
      .poll(now)
      .catch(() => {})
      .finally(() => {
        tcpPollInFlight = null
      })
    return tcpPollInFlight
  }

  const sendControlFrame = async (frame: Record<string, unknown>, timeoutMs = 20_000): Promise<void> => {
    const bytes = encodeControlFrame(frame)
    const connId = await tcp.connect(sellerCompressedHex, Date.now())
    let offset = 0
    let marker: Awaited<ReturnType<typeof tcp.writeWithMarker>>['marker'] | null = null
    const started = Date.now()
    while (Date.now() - started < timeoutMs && !closed) {
      signal?.throwIfAborted()
      const now = Date.now()
      await pollTcpSerialized(now)
      const st = await tcp.state(connId)
      if ((st === State.Established || st === State.CloseWait) && offset < bytes.length) {
        const res = await tcp.writeWithMarker(connId, bytes.subarray(offset), now)
        offset += res.accepted
        if (offset === bytes.length) marker = res.marker
      }
      if (marker) {
        const status = await tcp.markerStatus(marker)
        if (status === MarkerStatus.Acked) {
          await tcp.close(connId, now).catch(() => {})
          return
        }
        if (status === MarkerStatus.ConnectionGone) {
          throw new Error('Exit control connection closed before acknowledgment')
        }
      }
      await new Promise((r) => setTimeout(r, 25))
    }
    await tcp.abort(connId).catch(() => {})
    throw new Error('Exit control send timed out')
  }

  const handleControlFrame = (parsed: { v?: number; frame?: Record<string, unknown> }) => {
    const f = parsed.frame
    if (!f) return
    if (f.kind === 'paid_route_payment_ack' && typeof f.id === 'string') {
      ackedPaymentIds.add(f.id)
    } else if (f.kind === 'paid_route_session_open_ack' && typeof f.lease_id === 'string') {
      ackedLeaseIds.add(f.lease_id)
    } else if (f.kind === 'ping' && typeof f.sent_at === 'number') {
      const pong = encodeControlFrame({
        kind: 'pong',
        network_id: typeof f.network_id === 'string' ? f.network_id : '',
        sent_at: f.sent_at,
        replied_at: Math.floor(Date.now() / 1000),
      })
      void node.sendEndpointData({ dst: sellerCompressedHex, payload: pong }).catch(() => {})
    }
  }

  node.on('endpointData', (ev) => {
    if (closed) return
    if (ev.peerId && ev.peerId.toLowerCase() !== offer.sellerPubkey) return
    const ctrl = tryDecodeControlFrame(ev.payload)
    if (ctrl) {
      handleControlFrame(ctrl)
      return
    }
    if (ev.payload.length >= 20 && (ev.payload[0] >> 4) === 4) {
      rxBytes += ev.payload.length
      rxPackets++
      for (const h of packetHandlers) {
        try {
          h(ev.payload)
        } catch {
          /* Isolate packet listener errors. */
        }
      }
      void maybeTopUpPayment()
    }
  })

  // Serialized TCP pump for inbound control ACKs & retransmission timers (never overlaps)
  const inboundStreams = new Map<number, Uint8Array[]>()
  let pumpRunning = false
  const pumpOnce = async () => {
    if (closed || pumpRunning) return
    pumpRunning = true
    try {
      const now = Date.now()
      await pollTcpSerialized(now)
      while (true) {
        const inId = await tcp.accept().catch(() => undefined)
        if (inId === undefined) break
        inboundStreams.set(inId, [])
      }
      for (const [inId, chunks] of [...inboundStreams.entries()]) {
        const st = await tcp.state(inId).catch(() => undefined)
        if (st === State.Established || st === State.CloseWait) {
          const data = await tcp.read(inId, 16384, now).catch(() => new Uint8Array(0))
          if (data.length) {
            chunks.push(data)
            const full = concatUint8(chunks)
            const decoded = tryDecodeControlFrame(full)
            if (decoded) {
              handleControlFrame(decoded)
              await tcp.close(inId, now).catch(() => {})
              inboundStreams.delete(inId)
            }
          }
        }
        if (st === undefined) inboundStreams.delete(inId)
      }
    } finally {
      pumpRunning = false
    }
  }
  let pumpTimer: ReturnType<typeof setInterval> | null = null
  const startPumpTimer = () => {
    if (closed || pumpTimer) return
    pumpTimer = setInterval(() => {
      void pumpOnce()
    }, 30)
  }
  const stopPumpTimer = () => {
    if (pumpTimer) {
      clearInterval(pumpTimer)
      pumpTimer = null
    }
  }

  const cleanupOnError = async () => {
    closed = true
    stopPumpTimer()
    await tcp.dispose().catch(() => {})
    await node.stop().catch(() => {})
  }

  const triggerNearCapacityIfNeeded = (channel: OpenedSpilmanChannel, delivered: number) => {
    if (nearCapacityFired) return
    const needsRenewal = channelNeedsRenewal(
      {
        setupTimestamp: channel.params.setupTimestamp,
        expiryTimestamp: channel.params.expiryTimestamp,
        capacity: channel.params.capacity,
        acceptedTerms,
        priceMsatPerGb: acceptedTerms.priceMsatPerGb,
      },
      delivered,
    )
    if (!needsRenewal) return
    nearCapacityFired = true
    try {
      options.onNearCapacity?.()
    } catch {
      /* Isolate listener errors. */
    }
  }

  const maybeTopUpPayment = async () => {
    const channel = activeChannel
    if (closed || paymentInFlight || !channel || acceptedTerms.priceMsatPerGb <= 0) return
    const delivered = priorDeliveredBytes + txBytes + rxBytes
    const billable = Math.max(0, delivered - acceptedTerms.freeProbeUnits)
    const dueMsat = Math.ceil((billable * acceptedTerms.priceMsatPerGb) / 1_000_000_000)
    // Proactively start preparing replacement channel at 50% credit used OR <= 60s before
    // the 12h seller auto-collection cutoff (matches `nostr-vpn::buyer_session_needs_renewal`).
    triggerNearCapacityIfNeeded(channel, delivered)
    // Top up proactively whenever remaining prepaid buffer drops under 250 msat
    const paidMsat = paidSat * 1000
    if (dueMsat + 250 < paidMsat) return
    if (paidSat >= channel.params.capacity) {
      triggerNearCapacityIfNeeded(channel, delivered)
      return
    }
    const targetSat = Math.min(channel.params.capacity, Math.max(paidSat + 1, Math.ceil((dueMsat + 500) / 1000)))
    if (targetSat <= paidSat) return

    paymentInFlight = true
    try {
      const nextPaidMsat = targetSat * 1000
      const payment = channel.signBalance(targetSat, false)
      const envelope = {
        version: 1,
        service_id: offer.offerId,
        lease_id: leaseId,
        buyer: buyerNpub,
        seller: offer.sellerNpub,
        sent_at_unix: Math.floor(Date.now() / 1000),
        payload: {
          type: 'balance_update',
          delivered_units: delivered,
          amount_due_msat: dueMsat,
          paid_msat: nextPaidMsat,
          payment,
        },
      }
      const envId = bytesToHex(sha256(UTF8.encode(JSON.stringify(envelope))))
      await sendControlFrame({ kind: 'paid_route_payment', id: envId, envelope }, 8_000)
      paidSat = targetSat
      persistChannelRecord(channel, paidSat)
      triggerNearCapacityIfNeeded(channel, delivered)
    } catch {
      /* Retry on next packet batch if transiently dropped. */
    } finally {
      paymentInFlight = false
    }
  }

  let fundedFromWallet = false
  let fundedMintUrl = ''
  let fundedSat = 0
  try {
    let seedCount = 0
    const unsubPeer = node.on('peer', (ev) => {
      if (ev.state === 'connected') seedCount++
    })
    await node.start()
    const seedDeadline = Date.now() + 8_000
    while (seedCount === 0 && Date.now() < seedDeadline) {
      signal?.throwIfAborted()
      await new Promise((r) => setTimeout(r, 80))
    }
    if (seedCount === 0) {
      unsubPeer()
      throw new Error('Could not connect to any FIPS seed relay')
    }
    // Give additional seed relays a short window to finish connecting so multi-seed
    // tree routing survives a single congested or partitioned seed relay.
    if (seedUrls.length > 1 && seedCount < seedUrls.length) {
      const allSeedsDeadline = Date.now() + 2_500
      while (seedCount < seedUrls.length && Date.now() < allSeedsDeadline) {
        signal?.throwIfAborted()
        await new Promise((r) => setTimeout(r, 80))
      }
    }
    unsubPeer()
    // Tree routing convergence window so multi-hop routes through seeds settle
    await new Promise((r) => setTimeout(r, 1500))
    signal?.throwIfAborted()

    // 3) Pre-flight reachability probe BEFORE withdrawing wallet funds or locking Cashu proofs
    onStatus?.(`Reaching exit (${offer.country || offer.offerId})…`)
    let probeEstablished = false
    let probeError: unknown = null
    for (let attempt = 0; attempt < 2 && !probeEstablished; attempt++) {
      signal?.throwIfAborted()
      let probeConnId: number | null = null
      try {
        probeConnId = await tcp.connect(sellerCompressedHex, Date.now())
        const probeDeadline = Date.now() + 6_500
        while (Date.now() < probeDeadline && !closed) {
          signal?.throwIfAborted()
          const now = Date.now()
          await pollTcpSerialized(now)
          const st = await tcp.state(probeConnId)
          if (st === State.Established || st === State.CloseWait) {
            probeEstablished = true
            await tcp.close(probeConnId, now).catch(() => {})
            probeConnId = null
            break
          }
          if (st === undefined) break
          await new Promise((r) => setTimeout(r, 25))
        }
      } catch (err) {
        probeError = err
      } finally {
        if (probeConnId !== null) {
          await tcp.abort(probeConnId).catch(() => {})
        }
      }
      if (!probeEstablished && attempt === 0) {
        await new Promise((r) => setTimeout(r, 1_000))
      }
    }
    if (!probeEstablished) {
      throw probeError instanceof Error ? probeError : new Error('Exit node is unreachable over FIPS')
    }
    signal?.throwIfAborted()

    // 4) Exit is proven reachable — reuse open Spilman channel if available, else fund & open new one
    let channel: OpenedSpilmanChannel
    if (resumingChannel && reusableRecord) {
      onStatus?.(`Resuming open channel (${offer.country || offer.offerId})…`)
      channel = resumingChannel
      mintUrl = reusableRecord.mintUrl
      expiresUnix = reusableRecord.expiryTimestamp
      leaseId =
        reusableRecord.leaseId || `bt-${Math.floor(Date.now() / 1000)}-${Math.random().toString(16).slice(2, 10)}`
      activeChannel = channel
    } else {
      if (!effectiveToken && options.fundCashuToken) {
        onStatus?.('Funding exit from wallet…')
        const requestedSat = Math.min(offer.maxChannelCapacitySat, options.maxChannelSat ?? 16)
        const funded = await options.fundCashuToken({
          offer,
          amountSat: requestedSat,
          splitLegs: options.splitLegs,
          signal,
        })
        if (funded?.trim()) {
          effectiveToken = funded.trim()
          fundedFromWallet = true
        }
      }

      if (!effectiveToken) {
        throw new Error(`Add sats on ${formatMintHosts(offer.mints)} in wallet.iris.to or paste a token.`)
      }

      onStatus?.('Reading Cashu token…')
      const decoded = decodeCashuToken(effectiveToken)
      fundedMintUrl = decoded.mintUrl
      fundedSat = decoded.proofs.reduce((sum, p) => sum + p.amount, 0)
      const decodedMintNorm = normalizeMintUrl(decoded.mintUrl)
      const matchedOfferMint = offer.mints.find((m) => normalizeMintUrl(m) === decodedMintNorm)
      if (!matchedOfferMint) {
        throw new Error(`Cashu token mint (${decoded.mintUrl}) is not accepted by this exit node`)
      }
      mintUrl = matchedOfferMint
      const keyset: MintKeysetInfo = await fetchMintActiveSatKeyset(mintUrl, signal)
      const inputProofs: CashuProof[] = decoded.proofs
      signal?.throwIfAborted()

      onStatus?.('Opening Cashu Spilman channel…')
      const nowSec = Math.floor(Date.now() / 1000)
      expiresUnix = nowSec + Math.min(offer.channelExpirySecs, 86_400)
      leaseId = `bt-${nowSec}-${Math.random().toString(16).slice(2, 10)}`
      channel = await openSpilmanChannel({
        mintUrl,
        keyset,
        inputProofs,
        senderSecretHex: buyerSecretHex,
        receiverPubkeyHex: offer.receiverPubkeyHex,
        expiryTimestamp: expiresUnix,
        outputVersion: offer.outputVersion,
        maxCapacitySat: Math.min(offer.maxChannelCapacitySat, options.maxChannelSat ?? 64),
        signal,
      })
      activeChannel = channel
      // Persist funding record immediately after swap so unspent sats or expired locks can always be reclaimed.
      persistChannelRecord(channel, 0)
      // Persist leftover change immediately after the swap commits on the mint so
      // subsequent FIPS/network failures never lose unspent change proofs.
      if (options.cashuToken?.trim()) {
        const nextToken =
          channel.changeProofs.length > 0
            ? encodeCashuToken(mintUrl, channel.changeProofs, keyset.unit)
            : ''
        try {
          options.onChangeToken?.(nextToken)
        } catch {
          /* Ignore storage callback errors. */
        }
      }
      signal?.throwIfAborted()
    }

    // 5) Send funded ChannelOpen (initial 1 sat, or preserved lastPaidSat when resuming) and await Ack
    startPumpTimer()
    onStatus?.(`Authenticating with exit (${offer.country || offer.offerId})…`)
    const initialSat = Math.min(
      channel.params.capacity,
      Math.max(1, reusableRecord ? reusableRecord.lastPaidSat : 1),
    )
    const initialPaidMsat = initialSat * 1000
    const openPayment = channel.signBalance(initialSat, true)
    const openEnvelope = {
      version: 1,
      service_id: offer.offerId,
      lease_id: leaseId,
      buyer: buyerNpub,
      seller: offer.sellerNpub,
      sent_at_unix: Math.floor(Date.now() / 1000),
      payload: {
        type: 'channel_open',
        mint_url: mintUrl,
        unit: 'sat',
        capacity: channel.params.capacity,
        expires_unix: expiresUnix,
        receiver_pubkey_hex: offer.receiverPubkeyHex,
        paid_msat: initialPaidMsat,
        payment: openPayment,
      },
    }
    const openEnvId = bytesToHex(sha256(UTF8.encode(JSON.stringify(openEnvelope))))
    for (let attempt = 0; attempt < 2 && !ackedPaymentIds.has(openEnvId); attempt++) {
      await sendControlFrame({ kind: 'paid_route_payment', id: openEnvId, envelope: openEnvelope })
      const waitUntil = Date.now() + 5_500
      while (!ackedPaymentIds.has(openEnvId) && Date.now() < waitUntil) {
        signal?.throwIfAborted()
        await new Promise((r) => setTimeout(r, 40))
      }
    }
    if (!ackedPaymentIds.has(openEnvId)) {
      throw new Error('Exit node did not acknowledge Cashu Spilman channel')
    }
    paidSat = initialSat
    persistChannelRecord(channel, paidSat)

    // 6) Bind buyer tunnel IP via PaidRouteSessionOpen and await PaidRouteSessionOpenAck
    for (let attempt = 0; attempt < 2 && !ackedLeaseIds.has(leaseId); attempt++) {
      await sendControlFrame({
        kind: 'paid_route_session_open',
        open: {
          version: offer.version,
          service_id: offer.offerId,
          lease_id: leaseId,
          channel_id: channel.channelId,
          seller_npub: offer.sellerNpub,
          buyer_tunnel_ip: buyerTunnelIp,
          expires_at_unix: expiresUnix,
        },
      })
      const waitUntil = Date.now() + 5_500
      while (!ackedLeaseIds.has(leaseId) && Date.now() < waitUntil) {
        signal?.throwIfAborted()
        await new Promise((r) => setTimeout(r, 40))
      }
    }
    if (!ackedLeaseIds.has(leaseId)) {
      throw new Error('Exit node did not acknowledge IPv4 tunnel session')
    }
    recordExitHealthSuccess(offer.sellerPubkey, {
      latencyMs: Math.max(1, Date.now() - connectStartedAt),
    })
    onStatus?.(`Exit connected (${offer.country || offer.offerId})`)
  } catch (err) {
    const errMsg = err instanceof Error ? err.message : String(err)
    const isExitTransportFailure =
      !signal?.aborted &&
      /unreachable over FIPS|did not acknowledge|control connection closed|Could not connect to any FIPS/i.test(
        errMsg,
      )
    if (isExitTransportFailure) {
      recordExitHealthFailure(offer.sellerPubkey)
    }
    // If a brand-new swap committed on the mint but the exit failed before acknowledging
    // `channel_open`, mark the unacknowledged channel closed so it is never mistaken for an
    // active reusable channel while still remaining eligible for expiry refund.
    if (!resumingChannel && activeChannel && paidSat === 0) {
      persistChannelRecord(activeChannel, 0, Math.floor(Date.now() / 1000))
    }
    // If wallet withdrew a token and opening failed before committing the Spilman swap,
    // return the unspent token back to the wallet immediately.
    if (fundedFromWallet && !activeChannel && effectiveToken && fundedSat > 0 && options.onReclaimToken) {
      await Promise.resolve(options.onReclaimToken(effectiveToken, fundedSat, fundedMintUrl)).catch(() => {})
    }
    await cleanupOnError()
    throw err
  }

  const channel = activeChannel
  if (!channel) {
    await cleanupOnError()
    throw new Error('Spilman channel was not initialized')
  }

  return {
    localIp,
    mtu: DEFAULT_EXIT_MTU,
    async sendPacket(ipv4: Uint8Array): Promise<void> {
      if (closed) return
      txBytes += ipv4.length
      txPackets++
      await node.sendEndpointData({ dst: sellerCompressedHex, payload: ipv4 })
      void maybeTopUpPayment()
    },
    onPacket(handler: (ipv4: Uint8Array) => void): () => void {
      packetHandlers.add(handler)
      return () => packetHandlers.delete(handler)
    },
    getStats(): ExitTunnelStats {
      return {
        connected: !closed,
        sellerPubkey: offer.sellerPubkey,
        sellerNpub: offer.sellerNpub,
        offerId: offer.offerId,
        country: offer.country,
        localIp: `${localIp[0]}.${localIp[1]}.${localIp[2]}.${localIp[3]}`,
        txBytes,
        rxBytes,
        txPackets,
        rxPackets,
        paidSat,
        capacitySat: channel.params.capacity,
        priceMsatPerGb: offer.priceMsatPerGb,
      }
    },
    async close(closeOpts?: { cooperativeClose?: boolean }): Promise<void> {
      if (closed) return
      const shouldSettle = closeOpts?.cooperativeClose !== false
      const delivered = priorDeliveredBytes + txBytes + rxBytes
      const billable = Math.max(0, delivered - offer.freeProbeUnits)
      const dueMsat =
        offer.priceMsatPerGb > 0 ? Math.ceil((billable * offer.priceMsatPerGb) / 1_000_000_000) : 0
      const finalSat = Math.min(
        channel.params.capacity,
        Math.max(paidSat, 1, Math.ceil(dueMsat / 1000)),
      )
      if (!shouldSettle) {
        // Preserve open Spilman channel across page refresh / idle disconnect so the next
        // session resumes with 0 extra sats locked and 0 mint calls.
        if (paidSat < channel.params.capacity) {
          persistChannelRecord(channel, Math.max(paidSat, 1))
        }
      } else {
        // Best-effort cooperative close so seller settles channel cleanly
        try {
          const closePay = channel.signBalance(finalSat, false)
          const closeEnv = {
            version: 1,
            service_id: offer.offerId,
            lease_id: leaseId,
            buyer: buyerNpub,
            seller: offer.sellerNpub,
            sent_at_unix: Math.floor(Date.now() / 1000),
            payload: {
              type: 'cooperative_close',
              final_paid_msat: finalSat * 1000,
              payment: closePay,
            },
          }
          const closeId = bytesToHex(sha256(UTF8.encode(JSON.stringify(closeEnv))))
          await sendControlFrame({ kind: 'paid_route_payment', id: closeId, envelope: closeEnv }, 2000)
        } catch {
          /* Non-fatal on teardown. */
        }
        const closedAtSec = Math.floor(Date.now() / 1000)
        if (finalSat >= channel.params.capacity) {
          removeStoredReclaim(channel.channelId)
        } else {
          persistChannelRecord(channel, finalSat, closedAtSec)
          if (options.onReclaimToken && typeof window !== 'undefined') {
            const deliver = options.onReclaimToken
            // Sellers settle closed channels asynchronously (typically 15-60s); check without blocking close.
            for (const delayMs of [15_000, 45_000, 80_000]) {
              setTimeout(() => {
                void reclaimPendingSpilmanChannels(deliver).catch(() => {})
              }, delayMs)
            }
          }
        }
      }
      closed = true
      stopPumpTimer()
      packetHandlers.clear()
      await tcp.dispose().catch(() => {})
      await node.stop().catch(() => {})
    },
  }
}

/**
 * Cooperatively closes a preserved (currently disconnected) Spilman channel over FIPS so
 * the seller settles unspent sats promptly, then schedules NUT-09 reclaim back into the wallet.
 */
export async function closeAndReclaimSpilmanChannel(
  channelId: string,
  deliverToken?: (token: string, amountSat: number, mintUrl: string) => Promise<void> | void,
  signal?: AbortSignal,
): Promise<{ closed: boolean; reclaimedSat: number }> {
  const record = readStoredReclaims().find((r) => r.channelId === channelId)
  if (!record) return { closed: false, reclaimedSat: 0 }

  const nowSec = Math.floor(Date.now() / 1000)
  const finalSat = Math.min(record.capacity, Math.max(1, record.lastPaidSat))
  const alreadyClosed = typeof record.closedAt === 'number' && record.closedAt > 0
  const isExpired = nowSec > record.expiryTimestamp

  if (!alreadyClosed && !isExpired && record.sellerPubkey && record.offerId && record.sellerNpub && record.leaseId) {
    let node: FipsNode | null = null
    let tcp: FipsTcpEndpoint | null = null
    try {
      const identity = await identityFromSecretKey(hexToBytes(record.senderSecretHex))
      const buyerPubkeyXOnly = toHex(identity.publicKey).slice(2)
      const buyerNpub = nip19.npubEncode(buyerPubkeyXOnly)
      const sellerCompressedHex = `02${record.sellerPubkey.toLowerCase()}`
      const channel = restoreSpilmanChannel(record)
      const wsTransport = new WebSocketTransport({ seedUrls: [...DEFAULT_FIPS_SEEDS] })
      node = new FipsNode({
        identity,
        transports: [wsTransport],
        forwarding: false,
        routingMode: 'tree',
      })
      tcp = new FipsTcpEndpoint(
        {
          registerService: (port, handler) => node!.registerService(port, handler),
          sendDatagram: async (args) => {
            await node!.sendDatagram(args).catch(() => {})
          },
        },
        FIPS_STATE_CONTROL_PORT,
      )
      let seedCount = 0
      const unsubPeer = node.on('peer', (ev) => {
        if (ev.state === 'connected') seedCount++
      })
      await node.start()
      const deadline = Date.now() + 5_000
      while (seedCount === 0 && Date.now() < deadline && !signal?.aborted) {
        await new Promise((r) => setTimeout(r, 80))
      }
      unsubPeer()
      if (seedCount > 0 && !signal?.aborted) {
        await new Promise((r) => setTimeout(r, 1_200))
        const closePay = channel.signBalance(finalSat, false)
        const closeEnv = {
          version: 1,
          service_id: record.offerId,
          lease_id: record.leaseId,
          buyer: buyerNpub,
          seller: record.sellerNpub,
          sent_at_unix: nowSec,
          payload: {
            type: 'cooperative_close',
            final_paid_msat: finalSat * 1000,
            payment: closePay,
          },
        }
        const closeId = bytesToHex(sha256(UTF8.encode(JSON.stringify(closeEnv))))
        const bytes = encodeControlFrame({ kind: 'paid_route_payment', id: closeId, envelope: closeEnv })
        const connId = await tcp.connect(sellerCompressedHex, Date.now())
        let offset = 0
        let marker: Awaited<ReturnType<typeof tcp.writeWithMarker>>['marker'] | null = null
        const sendDeadline = Date.now() + 6_500
        while (Date.now() < sendDeadline && !signal?.aborted) {
          const now = Date.now()
          await tcp.poll(now).catch(() => {})
          const st = await tcp.state(connId)
          if ((st === State.Established || st === State.CloseWait) && offset < bytes.length) {
            const res = await tcp.writeWithMarker(connId, bytes.subarray(offset), now)
            offset += res.accepted
            if (offset === bytes.length) marker = res.marker
          }
          if (marker) {
            const status = await tcp.markerStatus(marker)
            if (status === MarkerStatus.Acked || status === MarkerStatus.ConnectionGone) break
          }
          if (st === undefined) break
          await new Promise((r) => setTimeout(r, 25))
        }
        await tcp.close(connId, Date.now()).catch(() => {})
      }
    } catch {
      /* Seller offline or transient error — still mark closed for reclaim/expiry refund. */
    } finally {
      await tcp?.dispose().catch(() => {})
      await node?.stop().catch(() => {})
    }
  }

  if (finalSat >= record.capacity) {
    removeStoredReclaim(record.channelId)
    return { closed: true, reclaimedSat: 0 }
  }

  upsertStoredReclaim({
    ...record,
    lastPaidSat: finalSat,
    closedAt: record.closedAt ?? nowSec,
    updatedAt: Date.now(),
  })

  let reclaimedSat = 0
  if (deliverToken) {
    reclaimedSat = await reclaimPendingSpilmanChannels(deliverToken, {
      signal,
      minCloseAgeSec: 0,
    }).catch(() => 0)
    if (reclaimedSat === 0 && typeof window !== 'undefined') {
      for (const delayMs of [15_000, 45_000, 80_000]) {
        setTimeout(() => {
          void reclaimPendingSpilmanChannels(deliverToken).catch(() => {})
        }, delayMs)
      }
    }
  }
  return { closed: true, reclaimedSat }
}
