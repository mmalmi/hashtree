/**
 * Lightweight localStorage persistence for Nostr VPN Cashu Spilman channels, durable per-mint
 * retry/cooldown state, and local exit health observations (modeled on `nostr-vpn` core invariants).
 *
 * Intentionally has ZERO heavy crypto/FIPS imports so App startup, Active tab hydration, and
 * Settings render immediately without pulling `@fips/*` or `@noble/*` into the initial bundle.
 */

export interface StoredCashuProof {
  C: string
  amount: number
  dleq?: { e: string; r: string; s: string }
  id: string
  secret: string
  witness?: string
}

export interface AcceptedChannelTerms {
  priceMsatPerGb: number
  freeProbeUnits: number
  graceUnits: number
  channelExpirySecs: number
}

export interface SpilmanChannelRecord {
  version: 1
  mintUrl: string
  unit: string
  outputVersion: 1 | 2
  channelId: string
  capacity: number
  fundingTokenAmount: number
  keysetId: string
  inputFeePpk: number
  maximumAmount: number
  setupTimestamp: number
  senderPubkeyHex: string
  receiverPubkeyHex: string
  expiryTimestamp: number
  channelSecretHex: string
  senderSecretHex: string
  fundingProofs: StoredCashuProof[]
  lastPaidSat: number
  closedAt?: number
  // Optional metadata for seamless channel reuse, traffic-based renewal & Active tab display:
  sellerPubkey?: string
  sellerNpub?: string
  offerId?: string
  country?: string
  priceMsatPerGb?: number
  acceptedTerms?: AcceptedChannelTerms
  leaseId?: string
  deliveredBytes?: number
  usageStartedAt?: number
  keysetAmountsDesc?: number[]
  updatedAt?: number
}

export interface MintRetryRecord {
  consecutiveFailures: number
  retryAtUnix: number
  error: string
}

export interface LocalExitHealthRecord {
  sellerPubkey: string
  usable: boolean
  consecutiveFailures: number
  successCount: number
  lastSuccessAt: number
  lastFailedAt: number
  latencyMs?: number
  downBps?: number
}

export const SPILMAN_RECLAIM_STORAGE_KEY = 'iris-torrents.spilman-reclaim.v1'
export const MINT_RETRY_STORAGE_KEY = 'iris-torrents.mint-retries.v1'
export const EXIT_HEALTH_STORAGE_KEY = 'iris-torrents.exit-health.v1'

export const PAID_ROUTE_MIN_CHANNEL_EXPIRY_SECS = 300
export const PAID_ROUTE_AUTO_MAX_CHANNEL_CAPACITY_SAT = 100
export const CHANNEL_TARGET_BYTES = 100 * 1024 * 1024 // 100 MiB cold-start budget (nostr-vpn parity)
export const CHANNEL_TARGET_SECS = 60 * 60 // 1h steady-state renewal horizon
const MAX_COLLECTION_LIFETIME_SECS = 12 * 60 * 60 // 12h max routing window before 24h refund locktime
const MAX_STORED_CHANNELS = 32
const MAX_STORED_MINTS = 32
const MAX_STORED_EXIT_HEALTH = 64
const MIN_REUSE_ROUTING_MARGIN_SEC = 120
const EXIT_FAILURE_PENALTY_TTL_SECS = 30 * 60
const EXIT_HEALTH_MAX_AGE_SECS = 7 * 24 * 60 * 60

export function normalizeMintKey(raw: string): string {
  const trimmed = raw.trim().replace(/\/+$/, '')
  if (!trimmed) return ''
  try {
    const u = new URL(trimmed)
    const path = u.pathname.replace(/\/+$/, '')
    return `${u.protocol.toLowerCase()}//${u.host.toLowerCase()}${path}`
  } catch {
    return trimmed
  }
}

/**
 * Sellers stop routing and auto-collect before the buyer's unilateral refund locktime so they
 * have a retry window: 24h channels route for 12h, shorter channels for half their lifetime,
 * longer channels still cap at 12h (matches `nostr-vpn::paid_route_collection_after_secs`).
 */
export function paidRouteCollectionAfterSecs(refundLifetimeSecs: number): number {
  if (!Number.isFinite(refundLifetimeSecs) || refundLifetimeSecs <= 1) return 0
  return Math.min(Math.floor(refundLifetimeSecs / 2), MAX_COLLECTION_LIFETIME_SECS)
}

/**
 * Effective routing cutoff for a Spilman channel (always earlier than the on-wire `expiryTimestamp`,
 * without ever shortening the on-wire funding locktime).
 */
export function channelRoutingExpiresAtUnix(
  record: Pick<SpilmanChannelRecord, 'setupTimestamp' | 'expiryTimestamp'>,
): number {
  if (!Number.isFinite(record.expiryTimestamp) || record.expiryTimestamp <= 0) return 0
  const lifetime = Math.max(0, record.expiryTimestamp - (record.setupTimestamp || 0))
  return (record.setupTimestamp || 0) + paidRouteCollectionAfterSecs(lifetime)
}

export function amountDueMsatForBytes(
  deliveredBytes: number,
  terms: Pick<AcceptedChannelTerms, 'priceMsatPerGb' | 'freeProbeUnits'>,
): number {
  if (!Number.isFinite(terms.priceMsatPerGb) || terms.priceMsatPerGb <= 0) return 0
  const billable = Math.max(0, Math.floor(deliveredBytes) - Math.max(0, terms.freeProbeUnits || 0))
  if (billable <= 0) return 0
  return Math.ceil((billable * terms.priceMsatPerGb) / 1_000_000_000)
}

/**
 * Recovery counts delivered traffic (not just prepaid `lastPaidSat`): a fully prepaid 1-sat
 * channel still has usable credit until delivered traffic reaches `capacity`, while an exhausted
 * channel cannot become usable again by replaying its opening payment (`nostr-vpn` parity).
 */
export function channelHasRemainingCapacity(record: SpilmanChannelRecord): boolean {
  if (record.capacity <= 0) return false
  const price = record.acceptedTerms?.priceMsatPerGb ?? record.priceMsatPerGb ?? 0
  if (price > 0) {
    const dueMsat = amountDueMsatForBytes(record.deliveredBytes ?? 0, {
      priceMsatPerGb: price,
      freeProbeUnits: record.acceptedTerms?.freeProbeUnits ?? 0,
    })
    return dueMsat < record.capacity * 1000
  }
  return record.lastPaidSat < record.capacity
}

/**
 * Proactive renewal trigger (matches `nostr-vpn::buyer_session_needs_renewal`):
 * start preparing a replacement channel at 50% traffic credit consumed OR within 60s of the
 * seller's routing/collection cutoff (never looping immediately on a fresh 0-byte open).
 */
export function channelNeedsRenewal(
  record: Pick<
    SpilmanChannelRecord,
    'setupTimestamp' | 'expiryTimestamp' | 'capacity' | 'acceptedTerms' | 'priceMsatPerGb'
  >,
  deliveredBytes: number,
  nowSec = Math.floor(Date.now() / 1000),
): boolean {
  const capacityMsat = Math.max(0, record.capacity) * 1000
  if (capacityMsat <= 0) return false
  const routingCutoff = channelRoutingExpiresAtUnix(record)
  if (routingCutoff > 0 && routingCutoff <= nowSec + 60) return true
  if (deliveredBytes <= 0) return false
  const price = record.acceptedTerms?.priceMsatPerGb ?? record.priceMsatPerGb ?? 0
  if (price <= 0) return false
  const dueMsat = amountDueMsatForBytes(deliveredBytes, {
    priceMsatPerGb: price,
    freeProbeUnits: record.acceptedTerms?.freeProbeUnits ?? 0,
  })
  return dueMsat >= Math.ceil(capacityMsat / 2)
}

/**
 * Refuse automatic renewal if the seller worsened price, expiry, free-probe, or grace terms
 * since this channel was originally accepted (`nostr-vpn::prepare_selected_renewal` parity).
 */
export function offerTermsWorsened(
  accepted: AcceptedChannelTerms,
  liveOffer: {
    priceMsatPerGb: number
    channelExpirySecs: number
    freeProbeUnits: number
    graceUnits: number
  },
): boolean {
  if (liveOffer.priceMsatPerGb > accepted.priceMsatPerGb) return true
  if (liveOffer.channelExpirySecs < PAID_ROUTE_MIN_CHANNEL_EXPIRY_SECS) return true
  if (liveOffer.freeProbeUnits < accepted.freeProbeUnits) return true
  if (liveOffer.graceUnits < accepted.graceUnits) return true
  return false
}

/**
 * Traffic-aware Spilman channel capacity sizing (matches `nostr-vpn::recommended_capacity_sat`):
 * - Cold start budgets `CHANNEL_TARGET_BYTES` (100 MiB) at the offer's price (min 2 sat when
 *   affordable so opening doesn't immediately sit at 100% paid).
 * - Once recent traffic is observed on the same seller/offer (within 1h), budgets 1 hour at
 *   the observed rate (with a >= 60s denominator so short bursts don't oversize), capped by
 *   routing lifetime, `offer.maxChannelCapacitySat`, `maxAutoCapSat`, and wallet balance.
 */
export function recommendedChannelCapacitySat(
  offer: {
    sellerPubkey: string
    offerId: string
    priceMsatPerGb: number
    maxChannelCapacitySat: number
    channelExpirySecs: number
  },
  options: {
    recentChannels?: readonly SpilmanChannelRecord[]
    walletBalanceSat?: number | null
    maxAutoCapSat?: number
    nowSec?: number
  } = {},
): number {
  const nowSec = options.nowSec ?? Math.floor(Date.now() / 1000)
  const maxCap = Math.max(
    1,
    Math.min(
      offer.maxChannelCapacitySat || 1000,
      options.maxAutoCapSat ?? PAID_ROUTE_AUTO_MAX_CHANNEL_CAPACITY_SAT,
    ),
  )
  const horizonSecs = Math.min(
    CHANNEL_TARGET_SECS,
    Math.max(60, paidRouteCollectionAfterSecs(offer.channelExpirySecs || 86_400)),
  )
  const channels = options.recentChannels ?? readStoredSpilmanChannels()
  const sellerLow = offer.sellerPubkey.toLowerCase()

  let trafficBytes = CHANNEL_TARGET_BYTES
  let newestUsageAt = 0
  for (const rec of channels) {
    if (!rec.sellerPubkey || rec.sellerPubkey.toLowerCase() !== sellerLow) continue
    if (rec.offerId && rec.offerId !== offer.offerId) continue
    const delivered = rec.deliveredBytes ?? 0
    if (delivered <= 0) continue
    const lastSec = Math.floor((rec.updatedAt ?? rec.setupTimestamp * 1000) / 1000)
    if (lastSec <= 0 || lastSec > nowSec + 300 || nowSec - lastSec > CHANNEL_TARGET_SECS) continue
    if (lastSec < newestUsageAt) continue
    newestUsageAt = lastSec
    const startedSec = rec.usageStartedAt ?? rec.setupTimestamp
    const elapsedSec = Math.max(60, lastSec - startedSec)
    const projected = Math.floor((delivered * horizonSecs) / elapsedSec)
    if (projected > trafficBytes) trafficBytes = projected
  }

  const price = Math.max(0, offer.priceMsatPerGb)
  const rawSat =
    price > 0
      ? Math.max(2, Math.ceil((price * trafficBytes) / (1_000_000_000 * 1_000)))
      : 2
  let capacity = Math.min(rawSat, maxCap)
  if (typeof options.walletBalanceSat === 'number' && Number.isFinite(options.walletBalanceSat)) {
    capacity = Math.min(capacity, Math.max(1, Math.floor(options.walletBalanceSat)))
  }
  return Math.max(1, capacity)
}

// ---------------------------------------------------------------------------
// Persisted Spilman channels
// ---------------------------------------------------------------------------

export function readStoredSpilmanChannels(): SpilmanChannelRecord[] {
  try {
    if (typeof localStorage === 'undefined') return []
    const raw = localStorage.getItem(SPILMAN_RECLAIM_STORAGE_KEY)
    if (!raw) return []
    const parsed = JSON.parse(raw)
    return Array.isArray(parsed) ? (parsed as SpilmanChannelRecord[]) : []
  } catch {
    return []
  }
}

export function writeStoredSpilmanChannels(list: readonly SpilmanChannelRecord[]): void {
  try {
    if (typeof localStorage === 'undefined') return
    if (!list.length) {
      localStorage.removeItem(SPILMAN_RECLAIM_STORAGE_KEY)
      return
    }
    localStorage.setItem(
      SPILMAN_RECLAIM_STORAGE_KEY,
      JSON.stringify(list.slice(-MAX_STORED_CHANNELS)),
    )
  } catch {
    /* Ignore storage quota or SSR errors. */
  }
}

export function upsertStoredSpilmanChannel(record: SpilmanChannelRecord): void {
  if (record.capacity <= 1 && record.lastPaidSat >= 1 && record.closedAt) return
  const list = readStoredSpilmanChannels()
  const nextRecord: SpilmanChannelRecord = {
    ...record,
    updatedAt: record.updatedAt ?? Date.now(),
  }
  const idx = list.findIndex((r) => r.channelId === record.channelId)
  if (idx >= 0) {
    list[idx] = { ...list[idx], ...nextRecord }
  } else {
    list.push(nextRecord)
  }
  writeStoredSpilmanChannels(list)
}

export function removeStoredSpilmanChannel(channelId: string): void {
  const list = readStoredSpilmanChannels()
  const next = list.filter((r) => r.channelId !== channelId)
  if (next.length !== list.length) writeStoredSpilmanChannels(next)
}

export function isReusableSpilmanChannel(
  record: SpilmanChannelRecord,
  offer: {
    sellerPubkey: string
    offerId: string
    receiverPubkeyHex: string
    outputVersion: 1 | 2
  },
  nowSec = Math.floor(Date.now() / 1000),
): boolean {
  if (typeof record.closedAt === 'number' && record.closedAt > 0) return false
  // Respect seller auto-collection cutoff (`setup + min(lifetime/2, 12h)`), never 24h refund locktime!
  if (channelRoutingExpiresAtUnix(record) <= nowSec + MIN_REUSE_ROUTING_MARGIN_SEC) return false
  // Only reuse channels the exit actually acknowledged (`lastPaidSat >= 1`) that still have traffic credit.
  if (record.lastPaidSat < 1 || !channelHasRemainingCapacity(record)) return false
  if (!record.senderSecretHex || !record.fundingProofs?.length) return false
  if (!record.sellerPubkey || !record.offerId) return false
  if (record.outputVersion !== offer.outputVersion) return false
  if (record.receiverPubkeyHex.toLowerCase() !== offer.receiverPubkeyHex.toLowerCase()) return false
  if (record.sellerPubkey.toLowerCase() !== offer.sellerPubkey.toLowerCase()) {
    return false
  }
  if (record.offerId !== offer.offerId) return false
  return true
}

/**
 * Finds the best open, routing-eligible, funded Spilman channel for `offer` that still has
 * remaining traffic credit so refreshes & reconnects reuse locked sats with zero mint calls.
 */
export function findReusableSpilmanChannel(
  offer: {
    sellerPubkey: string
    offerId: string
    receiverPubkeyHex: string
    outputVersion: 1 | 2
  },
  records: readonly SpilmanChannelRecord[] = readStoredSpilmanChannels(),
  nowSec = Math.floor(Date.now() / 1000),
): SpilmanChannelRecord | null {
  const matches = records.filter((r) => isReusableSpilmanChannel(r, offer, nowSec))
  if (!matches.length) return null
  // Prefer largest remaining capacity, then most recently updated.
  matches.sort((a, b) => {
    const remDiff = b.capacity - b.lastPaidSat - (a.capacity - a.lastPaidSat)
    if (remDiff !== 0) return remDiff
    return (b.updatedAt ?? b.setupTimestamp * 1000) - (a.updatedAt ?? a.setupTimestamp * 1000)
  })
  return matches[0]
}

export function listOpenSpilmanChannels(
  nowSec = Math.floor(Date.now() / 1000),
): SpilmanChannelRecord[] {
  return readStoredSpilmanChannels()
    .filter((r) => {
      if (typeof r.closedAt === 'number' && r.closedAt > 0) return false
      if (channelRoutingExpiresAtUnix(r) <= nowSec) return false
      if (r.lastPaidSat < 1 || !channelHasRemainingCapacity(r)) return false
      if (!r.sellerPubkey || !r.offerId) return false
      return true
    })
    .sort((a, b) => (b.updatedAt ?? b.setupTimestamp * 1000) - (a.updatedAt ?? a.setupTimestamp * 1000))
}

// ---------------------------------------------------------------------------
// Durable per-mint retry / cooldown backoff (`nostr-vpn::mint_retry` parity)
// ---------------------------------------------------------------------------

export function readMintRetries(): Record<string, MintRetryRecord> {
  try {
    if (typeof localStorage === 'undefined') return {}
    const raw = localStorage.getItem(MINT_RETRY_STORAGE_KEY)
    if (!raw) return {}
    const parsed = JSON.parse(raw)
    return parsed && typeof parsed === 'object' && !Array.isArray(parsed)
      ? (parsed as Record<string, MintRetryRecord>)
      : {}
  } catch {
    return {}
  }
}

function writeMintRetries(map: Record<string, MintRetryRecord>): void {
  try {
    if (typeof localStorage === 'undefined') return
    const entries = Object.entries(map)
    if (!entries.length) {
      localStorage.removeItem(MINT_RETRY_STORAGE_KEY)
      return
    }
    const trimmed = Object.fromEntries(
      entries.sort((a, b) => b[1].retryAtUnix - a[1].retryAtUnix).slice(0, MAX_STORED_MINTS),
    )
    localStorage.setItem(MINT_RETRY_STORAGE_KEY, JSON.stringify(trimmed))
  } catch {
    /* Ignore storage errors. */
  }
}

export function getMintRetryRecord(mintUrl: string): MintRetryRecord | null {
  const key = normalizeMintKey(mintUrl)
  if (!key) return null
  return readMintRetries()[key] ?? null
}

/** Cooldown timestamp for ALL mint operations (including routine 60s settlement polling). */
export function getMintRetryAtUnix(mintUrl: string): number {
  return getMintRetryRecord(mintUrl)?.retryAtUnix ?? 0
}

/**
 * Failure-only cooldown timestamp (routine settlement polling never blocks opening a new channel,
 * matching `nostr-vpn::buyer_mint_failure_retry_at`).
 */
export function getMintFailureRetryAtUnix(mintUrl: string): number {
  const rec = getMintRetryRecord(mintUrl)
  if (!rec || rec.consecutiveFailures <= 0) return 0
  return rec.retryAtUnix
}

export function parseRetryAfterSecs(headerValue: string | null | undefined, nowMs = Date.now()): number | undefined {
  if (!headerValue) return undefined
  const trimmed = headerValue.trim()
  if (!trimmed) return undefined
  const asNum = Number(trimmed)
  if (Number.isFinite(asNum) && asNum > 0) return Math.min(3600, Math.ceil(asNum))
  const parsedMs = Date.parse(trimmed)
  if (Number.isFinite(parsedMs) && parsedMs > nowMs) {
    return Math.min(3600, Math.ceil((parsedMs - nowMs) / 1000))
  }
  return undefined
}

/**
 * Record either a mint error (exponential backoff `10s * 2^(n-1)` capped at 600s, honoring
 * `Retry-After`) or a routine unsettled poll (60s cadence so background sweeps don't spam mints).
 */
export function deferMintRetry(
  mintUrl: string,
  options: {
    error?: string | null
    retryAfterSecs?: number
    nowSec?: number
  } = {},
): MintRetryRecord | null {
  const key = normalizeMintKey(mintUrl)
  if (!key) return null
  const nowSec = options.nowSec ?? Math.floor(Date.now() / 1000)
  const map = readMintRetries()
  const prev = map[key] ?? { consecutiveFailures: 0, retryAtUnix: 0, error: '' }
  const hasError = typeof options.error === 'string' && options.error.trim().length > 0
  // A routine poll cannot shorten an active server failure cooldown.
  if (!hasError && prev.retryAtUnix > nowSec) {
    return prev
  }
  const consecutiveFailures = hasError ? prev.consecutiveFailures + 1 : 0
  const exp = Math.min(Math.max(0, consecutiveFailures - 1), 6)
  const baseDelay = hasError ? Math.min(600, 10 << exp) : 60
  const delay = Math.max(baseDelay, Math.max(0, Math.floor(options.retryAfterSecs ?? 0)))
  const next: MintRetryRecord = {
    consecutiveFailures,
    retryAtUnix: Math.max(prev.retryAtUnix, nowSec + delay + 1),
    error: hasError ? options.error!.trim().slice(0, 160) : '',
  }
  map[key] = next
  writeMintRetries(map)
  return next
}

export function clearMintRetry(mintUrl: string, nowSec = Math.floor(Date.now() / 1000)): void {
  const key = normalizeMintKey(mintUrl)
  if (!key) return
  const map = readMintRetries()
  const cur = map[key]
  if (!cur) return
  if (cur.retryAtUnix <= nowSec || cur.consecutiveFailures > 0) {
    delete map[key]
    writeMintRetries(map)
  }
}

export function listCoolingDownMints(nowSec = Math.floor(Date.now() / 1000)): Map<string, MintRetryRecord> {
  const out = new Map<string, MintRetryRecord>()
  for (const [key, rec] of Object.entries(readMintRetries())) {
    if (rec.consecutiveFailures > 0 && rec.retryAtUnix > nowSec) {
      out.set(key, rec)
    }
  }
  return out
}

// ---------------------------------------------------------------------------
// Persisted local exit health / probe observations (`nostr-vpn` parity)
// ---------------------------------------------------------------------------

export function readLocalExitHealthMap(
  nowSec = Math.floor(Date.now() / 1000),
): Map<string, LocalExitHealthRecord> {
  const out = new Map<string, LocalExitHealthRecord>()
  try {
    if (typeof localStorage === 'undefined') return out
    const raw = localStorage.getItem(EXIT_HEALTH_STORAGE_KEY)
    if (!raw) return out
    const parsed = JSON.parse(raw)
    if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) return out
    for (const [k, v] of Object.entries(parsed as Record<string, LocalExitHealthRecord>)) {
      if (!v || typeof v !== 'object') continue
      const lastEvent = Math.max(v.lastSuccessAt || 0, v.lastFailedAt || 0)
      if (nowSec - lastEvent > EXIT_HEALTH_MAX_AGE_SECS) continue
      // Expire transient failure flags after EXIT_FAILURE_PENALTY_TTL_SECS so exits recover cleanly.
      const failureStale =
        !v.usable && v.lastFailedAt > 0 && nowSec - v.lastFailedAt > EXIT_FAILURE_PENALTY_TTL_SECS
      if (failureStale && v.successCount === 0) continue
      out.set(k.toLowerCase(), failureStale ? { ...v, usable: true, consecutiveFailures: 0 } : v)
    }
  } catch {
    /* Ignore malformed storage. */
  }
  return out
}

function writeLocalExitHealthMap(map: Map<string, LocalExitHealthRecord>): void {
  try {
    if (typeof localStorage === 'undefined') return
    if (map.size === 0) {
      localStorage.removeItem(EXIT_HEALTH_STORAGE_KEY)
      return
    }
    const entries = [...map.entries()]
      .sort(
        (a, b) =>
          Math.max(b[1].lastSuccessAt, b[1].lastFailedAt) -
          Math.max(a[1].lastSuccessAt, a[1].lastFailedAt),
      )
      .slice(0, MAX_STORED_EXIT_HEALTH)
    localStorage.setItem(EXIT_HEALTH_STORAGE_KEY, JSON.stringify(Object.fromEntries(entries)))
  } catch {
    /* Ignore storage errors. */
  }
}

export function recordExitHealthSuccess(
  sellerPubkey: string,
  metrics: { latencyMs?: number; downBps?: number; nowSec?: number } = {},
): void {
  const key = sellerPubkey.trim().toLowerCase()
  if (!key) return
  const nowSec = metrics.nowSec ?? Math.floor(Date.now() / 1000)
  const map = readLocalExitHealthMap(nowSec)
  const prev = map.get(key)
  map.set(key, {
    sellerPubkey: key,
    usable: true,
    consecutiveFailures: 0,
    successCount: (prev?.successCount ?? 0) + 1,
    lastSuccessAt: nowSec,
    lastFailedAt: prev?.lastFailedAt ?? 0,
    latencyMs: metrics.latencyMs ?? prev?.latencyMs,
    downBps: metrics.downBps ?? prev?.downBps,
  })
  writeLocalExitHealthMap(map)
}

export function recordExitHealthFailure(
  sellerPubkey: string,
  nowSec = Math.floor(Date.now() / 1000),
): void {
  const key = sellerPubkey.trim().toLowerCase()
  if (!key) return
  const map = readLocalExitHealthMap(nowSec)
  const prev = map.get(key)
  map.set(key, {
    sellerPubkey: key,
    usable: false,
    consecutiveFailures: (prev?.consecutiveFailures ?? 0) + 1,
    successCount: prev?.successCount ?? 0,
    lastSuccessAt: prev?.lastSuccessAt ?? 0,
    lastFailedAt: nowSec,
    latencyMs: prev?.latencyMs,
    downBps: prev?.downBps,
  })
  writeLocalExitHealthMap(map)
}
