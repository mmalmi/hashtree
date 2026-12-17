import { secp256k1, schnorr } from '@noble/curves/secp256k1.js'
import { sha256 } from '@noble/hashes/sha2.js'
import { bytesToHex, hexToBytes } from '@noble/hashes/utils.js'
import {
  clearMintRetry,
  deferMintRetry,
  parseRetryAfterSecs,
  type SpilmanChannelRecord,
} from './spilman-store.js'

const Point = secp256k1.Point
const CURVE_N = Point.Fn.ORDER
const UTF8 = new TextEncoder()
const HASH_TO_CURVE_DOMAIN = UTF8.encode('Secp256k1_HashToCurve_Cashu_')
const CHANNEL_SECRET_DOMAIN = UTF8.encode('Cashu_Spilman_channel_secret_v1')
const P2BK_STAGE1_DOMAIN = UTF8.encode('Cashu_Spilman_P2BK_v1')
const P2BK_STAGE2_EPHEMERAL_DOMAIN = UTF8.encode('Cashu_Spilman_P2BK_ephemeral_v1')
const NUT28_P2BK_DOMAIN = UTF8.encode('Cashu_P2BK_v1')

export interface CashuDleqProof {
  e: string
  r: string
  s: string
}

export interface CashuProof {
  C: string
  amount: number
  dleq?: CashuDleqProof
  id: string
  secret: string
  witness?: string
}

export interface CashuBlindedMessage {
  amount: number
  id: string
  B_: string
}

export interface CashuBlindSignature {
  amount: number
  id: string
  C_: string
  dleq?: { e: string; s: string }
}

export interface MintKeysetEntry {
  id: string
  unit: string
  active: boolean
  inputFeePpk: number
}

export interface MintKeysetInfo {
  keysetId: string
  unit: string
  inputFeePpk: number
  /** Map from denomination amount -> compressed pubkey hex */
  keys: Map<number, string>
  /** Positive denominations sorted descending */
  amountsDesc: number[]
  /** Optional map of all mint keysets (active + inactive) for NUT-02 short ID expansion & input fees */
  allKeysets?: ReadonlyMap<string, MintKeysetEntry>
}

export interface SpilmanChannelParams {
  outputVersion: 1 | 2
  mint: string
  unit: string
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
  keyset: MintKeysetInfo
}

export interface CashuSpilmanPaymentWire {
  channel_id: string
  balance: number
  signature: string
  params?: Record<string, unknown>
  funding_proofs?: CashuProof[]
}

export type SpilmanReclaimRecord = SpilmanChannelRecord

export interface OpenedSpilmanChannel {
  channelId: string
  params: SpilmanChannelParams
  paramsWire: Record<string, unknown>
  fundingProofs: CashuProof[]
  /** Unused input proofs plus any freshly minted change proofs when input exceeded maxCapacitySat. */
  changeProofs: CashuProof[]
  senderSecretHex: string
  signBalance(balance: number, includeFunding: boolean): CashuSpilmanPaymentWire
  toReclaimRecord(lastPaidSat: number, closedAt?: number): SpilmanReclaimRecord
}

function concatBytes(...parts: Uint8Array[]): Uint8Array {
  let len = 0
  for (const p of parts) len += p.length
  const out = new Uint8Array(len)
  let offset = 0
  for (const p of parts) {
    out.set(p, offset)
    offset += p.length
  }
  return out
}

function bytesToBigInt(bytes: Uint8Array): bigint {
  let out = 0n
  for (const b of bytes) out = (out << 8n) | BigInt(b)
  return out
}

function bigIntToBytes32(value: bigint): Uint8Array {
  return hexToBytes(value.toString(16).padStart(64, '0'))
}

function parseValidScalar(bytes: Uint8Array): bigint | null {
  if (bytes.length !== 32) return null
  const v = bytesToBigInt(bytes)
  if (v <= 0n || v >= CURVE_N) return null
  return v
}

function u32le(n: number): Uint8Array {
  const b = new Uint8Array(4)
  new DataView(b.buffer).setUint32(0, n, true)
  return b
}

/**
 * NUT-00 hash_to_curve: maps arbitrary bytes to a secp256k1 curve point with even Y.
 */
export function hashToCurve(message: Uint8Array): ReturnType<typeof Point.fromBytes> {
  const msgHash = sha256(concatBytes(HASH_TO_CURVE_DOMAIN, message))
  const preimage = new Uint8Array(36)
  preimage.set(msgHash, 0)
  for (let counter = 0; counter < 65536; counter++) {
    preimage.set(u32le(counter), 32)
    const digest = sha256(preimage)
    const compressed = new Uint8Array(33)
    compressed[0] = 0x02
    compressed.set(digest, 1)
    try {
      return Point.fromBytes(compressed)
    } catch {
      /* Retry next counter. */
    }
  }
  throw new Error('hashToCurve: no valid curve point found')
}

export function blindMessage(secret: Uint8Array, blindingScalar: bigint): string {
  const Y = hashToCurve(secret)
  const rG = Point.BASE.multiply(blindingScalar)
  return bytesToHex(Y.add(rG).toBytes(true))
}

export function unblindSignature(
  cBlindHex: string,
  blindingScalar: bigint,
  mintPubkeyHex: string,
): string {
  const C_ = Point.fromBytes(hexToBytes(cBlindHex))
  const K = Point.fromBytes(hexToBytes(mintPubkeyHex))
  const rK = K.multiply(blindingScalar)
  return bytesToHex(C_.subtract(rK).toBytes(true))
}

/**
 * Compute Cashu Spilman channel secret matching `cdk_spilman::compute_channel_secret`:
 * SHA256("Cashu_Spilman_channel_secret_v1" || SHA256(compressed_ECDH(mySecret, theirPubkey)))
 */
export function computeChannelSecretHex(mySecretHex: string, theirPubkeyHex: string): string {
  const sharedCompressed = secp256k1.getSharedSecret(
    hexToBytes(mySecretHex),
    hexToBytes(theirPubkeyHex),
    true,
  )
  const rawEcdh = sha256(sharedCompressed)
  return bytesToHex(sha256(concatBytes(CHANNEL_SECRET_DOMAIN, rawEcdh)))
}

function deriveBlindedPubkeyHex(pubkeyHex: string, tweakScalar: bigint): string {
  const pt = Point.fromBytes(hexToBytes(pubkeyHex))
  const effective = pt.toBytes(true)[0] === 3 ? pt.negate() : pt
  return bytesToHex(effective.add(Point.BASE.multiply(tweakScalar)).toBytes(true))
}

function signWithTweakedKeyHex(secretHex: string, msgDigest32: Uint8Array, tweakScalar: bigint): string {
  const skBytes = hexToBytes(secretHex)
  const pubCompressed = secp256k1.getPublicKey(skBytes, true)
  let d = bytesToBigInt(skBytes)
  if (pubCompressed[0] === 3) {
    d = CURVE_N - d
  }
  const tweaked = (d + tweakScalar) % CURVE_N
  if (tweaked === 0n) throw new Error('Tweaked secret key is zero')
  const sig = schnorr.sign(msgDigest32, bigIntToBytes32(tweaked))
  return bytesToHex(sig)
}

export function splitOrderedAmounts(target: number, keyset: MintKeysetInfo, maxAmount = 0): number[] {
  if (target === 0) return []
  let remaining = target
  const counts = new Map<number, number>()
  let totalOutputs = 0
  for (const denom of keyset.amountsDesc) {
    if (denom <= 0 || (maxAmount > 0 && denom > maxAmount)) continue
    const count = Math.floor(remaining / denom)
    if (count > 0) {
      totalOutputs += count
      if (totalOutputs > 10_000) throw new Error(`Target ${target} requires too many outputs`)
      remaining %= denom
      counts.set(denom, count)
    }
  }
  if (remaining !== 0) {
    throw new Error(`Cannot represent amount ${target} with keyset ${keyset.keysetId}`)
  }
  // Smallest-first order per Cashu/Spilman deterministic output convention
  const ascDenoms = [...counts.keys()].sort((a, b) => a - b)
  const out: number[] = []
  for (const d of ascDenoms) {
    const c = counts.get(d) ?? 0
    for (let i = 0; i < c; i++) out.push(d)
  }
  return out
}

export function valueAfterFees(nominal: number, keyset: MintKeysetInfo, maxAmount = 0): number {
  const amts = splitOrderedAmounts(nominal, keyset, maxAmount)
  if (keyset.inputFeePpk === 0) return nominal
  const fee = Math.ceil((keyset.inputFeePpk * amts.length) / 1000)
  return Math.max(0, nominal - fee)
}

export function inverseValueAfterFees(targetBalance: number, keyset: MintKeysetInfo, maxAmount = 0): number {
  if (targetBalance === 0 || keyset.inputFeePpk === 0) return targetBalance
  for (let nominal = targetBalance; nominal < targetBalance + 100_000; nominal++) {
    if (valueAfterFees(nominal, keyset, maxAmount) >= targetBalance) return nominal
  }
  throw new Error(`Could not invert fee for balance ${targetBalance}`)
}

export function computeChannelId(params: SpilmanChannelParams): string {
  const base = [
    params.mint,
    params.unit,
    params.capacity,
    params.fundingTokenAmount,
    params.keysetId,
    params.inputFeePpk,
    params.maximumAmount,
    params.setupTimestamp,
    params.senderPubkeyHex,
    params.receiverPubkeyHex,
    params.expiryTimestamp,
    params.channelSecretHex,
  ].join('|')
  const preimage = params.outputVersion === 2 ? `nvpn-spilman-output-v2|${base}` : base
  return bytesToHex(sha256(UTF8.encode(preimage)))
}

export function serializeChannelParamsWire(params: SpilmanChannelParams): Record<string, unknown> {
  // Alphabetical key order matches Rust serde_json::Map (BTreeMap) for exact envelope hashing.
  const out: Record<string, unknown> = {
    capacity: params.capacity,
    expiry_timestamp: params.expiryTimestamp,
    funding_token_amount: params.fundingTokenAmount,
    input_fee_ppk: params.inputFeePpk,
    keyset_id: params.keysetId,
    maximum_amount: params.maximumAmount,
    mint: params.mint,
  }
  if (params.outputVersion === 2) {
    out.output_version = 2
  }
  out.receiver_pubkey = params.receiverPubkeyHex
  out.sender_pubkey = params.senderPubkeyHex
  out.setup_timestamp = params.setupTimestamp
  out.unit = params.unit
  return out
}

export function sortJsonValueKeys(value: unknown): unknown {
  if (Array.isArray(value)) return value.map(sortJsonValueKeys)
  if (value && typeof value === 'object') {
    const out: Record<string, unknown> = {}
    for (const k of Object.keys(value as Record<string, unknown>).sort()) {
      const v = (value as Record<string, unknown>)[k]
      if (v !== undefined) out[k] = sortJsonValueKeys(v)
    }
    return out
  }
  return value
}

function deriveStage1BlindingScalar(params: SpilmanChannelParams, channelId: string, context: string): bigint {
  const secretBytes = hexToBytes(params.channelSecretHex)
  for (let retry = 0; retry <= 255; retry++) {
    const text = UTF8.encode(`${channelId}|${context}|${retry}`)
    const digest = sha256(concatBytes(P2BK_STAGE1_DOMAIN, secretBytes, text))
    const scalar = parseValidScalar(digest)
    if (scalar !== null) return scalar
  }
  throw new Error(`Failed to derive stage1 blinding scalar for ${context}`)
}

function deriveStage2TweakScalar(
  params: SpilmanChannelParams,
  channelId: string,
  role: 'sender' | 'receiver',
  amount: number,
  index: number,
): bigint {
  const secretBytes = hexToBytes(params.channelSecretHex)
  const ctx = role === 'sender' ? 'sender_stage2' : 'receiver_stage2'
  let ephemeralSecret: bigint | null = null
  for (let retry = 0; retry <= 255; retry++) {
    const text = UTF8.encode(`${channelId}|${ctx}|${amount}|${index}|${retry}`)
    const digest = sha256(concatBytes(P2BK_STAGE2_EPHEMERAL_DOMAIN, secretBytes, text))
    const scalar = parseValidScalar(digest)
    if (scalar !== null) {
      ephemeralSecret = scalar
      break
    }
  }
  if (ephemeralSecret === null) throw new Error(`Failed to derive stage2 ephemeral secret`)

  const rolePubkeyHex = role === 'sender' ? params.senderPubkeyHex : params.receiverPubkeyHex
  const rolePt = Point.fromBytes(hexToBytes(rolePubkeyHex))
  const sharedX = rolePt.multiply(ephemeralSecret).toBytes(true).subarray(1)

  const baseInput = concatBytes(NUT28_P2BK_DOMAIN, sharedX, new Uint8Array([0x00]))
  let scalar = parseValidScalar(sha256(baseInput))
  if (scalar === null) {
    scalar = parseValidScalar(sha256(concatBytes(baseInput, new Uint8Array([0xff]))))
  }
  if (scalar === null) throw new Error('Failed to derive NUT-28 P2BK scalar')
  return scalar
}

function deriveStage2BlindedPubkeyHex(
  params: SpilmanChannelParams,
  channelId: string,
  role: 'sender' | 'receiver',
  amount: number,
  index: number,
): string {
  const rolePubkeyHex = role === 'sender' ? params.senderPubkeyHex : params.receiverPubkeyHex
  const scalar = deriveStage2TweakScalar(params, channelId, role, amount, index)
  return deriveBlindedPubkeyHex(rolePubkeyHex, scalar)
}

interface DeterministicOutput {
  amount: number
  index: number
  secret: string
  blindingScalar: bigint
  blindedMessage: CashuBlindedMessage
}

function createDeterministicOutput(
  params: SpilmanChannelParams,
  channelId: string,
  context: 'funding' | 'sender' | 'receiver',
  amount: number,
  index: number,
): DeterministicOutput {
  const secretBytes = hexToBytes(params.channelSecretHex)
  const nonce = bytesToHex(
    sha256(concatBytes(secretBytes, UTF8.encode(`${channelId}|${context}|${amount}|nonce|${index}`))),
  )
  const blindingBytes = sha256(
    concatBytes(secretBytes, UTF8.encode(`${channelId}|${context}|${amount}|blinding|${index}`)),
  )
  const blindingScalar = parseValidScalar(blindingBytes)
  if (blindingScalar === null) throw new Error('Derived invalid blinding scalar')

  let secret: string
  if (context === 'funding') {
    const senderStage1 = deriveBlindedPubkeyHex(
      params.senderPubkeyHex,
      deriveStage1BlindingScalar(params, channelId, 'sender_stage1'),
    )
    const receiverStage1 = deriveBlindedPubkeyHex(
      params.receiverPubkeyHex,
      deriveStage1BlindingScalar(params, channelId, 'receiver_stage1'),
    )
    const senderRefund = deriveBlindedPubkeyHex(
      params.senderPubkeyHex,
      deriveStage1BlindingScalar(params, channelId, 'sender_stage1_refund'),
    )
    const tags = [
      ['pubkeys', receiverStage1],
      ['locktime', String(params.expiryTimestamp)],
      ['n_sigs', '2'],
      ['refund', senderRefund],
      ['n_sigs_refund', '1'],
      ['sigflag', 'SIG_ALL'],
    ]
    // Alphabetical object key order (data, nonce, tags) matching serde_json::json!
    secret = JSON.stringify(['P2PK', { data: senderStage1, nonce, tags }])
  } else {
    const pubkeyHex = deriveStage2BlindedPubkeyHex(params, channelId, context, amount, index)
    // output_version = 2 uses NUT-10 empty tags list []; legacy v1 uses null.
    secret = JSON.stringify([
      'P2PK',
      { data: pubkeyHex, nonce, tags: params.outputVersion === 2 ? [] : null },
    ])
  }

  const B_ = blindMessage(UTF8.encode(secret), blindingScalar)
  return {
    amount,
    index,
    secret,
    blindingScalar,
    blindedMessage: { amount, id: params.keysetId, B_ },
  }
}

function buildContextOutputs(
  params: SpilmanChannelParams,
  channelId: string,
  context: 'funding' | 'sender' | 'receiver',
  nominalAmount: number,
): DeterministicOutput[] {
  const amts = splitOrderedAmounts(nominalAmount, params.keyset, params.maximumAmount)
  const counts = new Map<number, number>()
  const outputs: DeterministicOutput[] = []
  for (const amt of amts) {
    const idx = counts.get(amt) ?? 0
    counts.set(amt, idx + 1)
    outputs.push(createDeterministicOutput(params, channelId, context, amt, idx))
  }
  return outputs
}

function signCommitmentBalance(
  params: SpilmanChannelParams,
  channelId: string,
  fundingProofs: readonly CashuProof[],
  senderSecretHex: string,
  balance: number,
): string {
  if (balance < 0 || balance > params.capacity) {
    throw new Error(`Balance ${balance} out of channel capacity ${params.capacity}`)
  }
  const afterStage1 = valueAfterFees(params.fundingTokenAmount, params.keyset, params.maximumAmount)
  const receiverNominal = inverseValueAfterFees(balance, params.keyset, params.maximumAmount)
  if (receiverNominal > afterStage1) {
    throw new Error(`Receiver nominal ${receiverNominal} exceeds post-stage1 ${afterStage1}`)
  }
  const senderNominal = afterStage1 - receiverNominal

  const receiverOutputs = buildContextOutputs(params, channelId, 'receiver', receiverNominal)
  const senderOutputs = buildContextOutputs(params, channelId, 'sender', senderNominal)

  // Stable sort by amount ascending (receiver before sender on ties — matches Rust sort_by_key)
  const combined = [...receiverOutputs, ...senderOutputs]
    .map((item, pos) => ({ item, pos }))
    .sort((a, b) => a.item.amount - b.item.amount || a.pos - b.pos)
    .map((x) => x.item.blindedMessage)

  let currentMsg = ''
  let nutshell020Msg = ''
  for (const p of fundingProofs) {
    currentMsg += p.secret + p.C
    nutshell020Msg += p.secret
  }
  for (const o of combined) {
    currentMsg += String(o.amount) + o.B_
    nutshell020Msg += o.B_
  }

  const tweak = deriveStage1BlindingScalar(params, channelId, 'sender_stage1')
  const currentSig = signWithTweakedKeyHex(senderSecretHex, sha256(UTF8.encode(currentMsg)), tweak)
  if (params.outputVersion === 1) {
    return currentSig
  }
  const nutshell020Sig = signWithTweakedKeyHex(senderSecretHex, sha256(UTF8.encode(nutshell020Msg)), tweak)
  return `sigall-compat-v1:${currentSig}:${nutshell020Sig}`
}

// ============================================================================
// Mint HTTP & Cashu Token Decoding
// ============================================================================

async function fetchMintJson(url: string, signal?: AbortSignal): Promise<Response> {
  try {
    return await fetch(url, { signal })
  } catch (err) {
    if (signal?.aborted) throw err
    // Some mint reverse proxies (e.g. nginx without Vary: Origin) serve cached GET responses
    // missing Access-Control-Allow-Origin after a non-browser request warms the cache.
    // A single cache-busting retry bypasses the stale proxy entry and gets CORS headers.
    const sep = url.includes('?') ? '&' : '?'
    return fetch(`${url}${sep}_=${Date.now()}`, { signal })
  }
}

export async function fetchMintActiveSatKeyset(mintUrl: string, signal?: AbortSignal): Promise<MintKeysetInfo> {
  const base = mintUrl.replace(/\/+$/, '')
  let mintHost = base
  try {
    mintHost = new URL(base).hostname
  } catch {
    /* Keep raw mint string. */
  }
  let ksRes: Response
  try {
    ksRes = await fetchMintJson(`${base}/v1/keysets`, signal)
  } catch (err) {
    if (!signal?.aborted) {
      deferMintRetry(base, { error: err instanceof Error ? err.message : 'Network error' })
    }
    throw err
  }
  if (!ksRes.ok) {
    const retryAfterSecs = parseRetryAfterSecs(ksRes.headers.get('retry-after'))
    const msg =
      ksRes.status === 403 || ksRes.status === 429
        ? `${mintHost} blocked or rate-limited this connection (HTTP ${ksRes.status}).`
        : `${mintHost} /v1/keysets failed (HTTP ${ksRes.status})`
    deferMintRetry(base, { error: msg, retryAfterSecs })
    throw new Error(msg)
  }
  const ksJson = (await ksRes.json()) as {
    keysets?: Array<{ id: string; unit: string; active: boolean; input_fee_ppk?: number }>
  }
  const allKeysets = new Map<string, MintKeysetEntry>()
  for (const k of ksJson.keysets ?? []) {
    if (!k?.id || typeof k.id !== 'string') continue
    const id = k.id.trim().toLowerCase()
    allKeysets.set(id, {
      id,
      unit: k.unit ?? 'sat',
      active: Boolean(k.active),
      inputFeePpk: k.input_fee_ppk ?? 0,
    })
  }
  const activeSat = (ksJson.keysets ?? []).find((k) => k.active && k.unit === 'sat')
  if (!activeSat) throw new Error(`No active sat keyset on ${base}`)

  const keysRes = await fetchMintJson(`${base}/v1/keys/${encodeURIComponent(activeSat.id)}`, signal)
  if (!keysRes.ok) throw new Error(`Mint /v1/keys/${activeSat.id} failed (${keysRes.status})`)
  const keysJson = (await keysRes.json()) as {
    keysets?: Array<{ id: string; unit: string; keys: Record<string, string> }>
  }
  const match = (keysJson.keysets ?? []).find((k) => k.id === activeSat.id) ?? keysJson.keysets?.[0]
  if (!match?.keys) throw new Error(`Mint keys missing for keyset ${activeSat.id}`)

  const keys = new Map<number, string>()
  for (const [amtStr, pub] of Object.entries(match.keys)) {
    const amt = Number(amtStr)
    if (Number.isSafeInteger(amt) && amt > 0 && typeof pub === 'string') {
      keys.set(amt, pub.toLowerCase())
    }
  }
  const amountsDesc = [...keys.keys()].sort((a, b) => b - a)
  return {
    keysetId: activeSat.id.trim().toLowerCase(),
    unit: activeSat.unit,
    inputFeePpk: activeSat.input_fee_ppk ?? 0,
    keys,
    amountsDesc,
    allKeysets,
  }
}

export function normalizeMintUrl(raw: string): string {
  const trimmed = raw.trim().replace(/\/+$/, '')
  try {
    const u = new URL(trimmed)
    // Lowercase scheme and host only — preserve case-sensitive paths like `/Bitcoin`!
    const path = u.pathname.replace(/\/+$/, '')
    return `${u.protocol.toLowerCase()}//${u.host.toLowerCase()}${path}`
  } catch {
    return trimmed
  }
}

function base64UrlEncode(bytes: Uint8Array): string {
  let b64: string
  if (typeof Buffer !== 'undefined') {
    b64 = Buffer.from(bytes).toString('base64')
  } else {
    let bin = ''
    for (let i = 0; i < bytes.length; i++) bin += String.fromCharCode(bytes[i])
    b64 = btoa(bin)
  }
  return b64.replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/, '')
}

export function encodeCashuToken(
  mintUrl: string,
  proofs: readonly CashuProof[],
  unit = 'sat',
): string {
  const payload = JSON.stringify({
    token: [{ mint: mintUrl.replace(/\/+$/, ''), proofs }],
    unit,
  })
  return `cashuA${base64UrlEncode(UTF8.encode(payload))}`
}

export function resolveInputProofKeysets(
  inputProofs: readonly CashuProof[],
  keyset: MintKeysetInfo,
): CashuProof[] {
  const knownIds = new Set<string>([keyset.keysetId.toLowerCase()])
  if (keyset.allKeysets) {
    for (const id of keyset.allKeysets.keys()) knownIds.add(id.toLowerCase())
  }
  const knownList = [...knownIds]
  return inputProofs.map((proof) => {
    const rawId = proof.id.trim().toLowerCase()
    // NUT-02 v2 keyset IDs (`01...` / `02...`, 66 hex chars) are encoded as 8-byte (16 hex char)
    // short prefixes inside `cashuB` tokens and must be expanded before calling `/v1/swap`.
    if (rawId.length === 16 && (rawId.startsWith('01') || rawId.startsWith('02'))) {
      const matches = knownList.filter((full) => full.length === 66 && full.startsWith(rawId))
      if (matches.length === 1) {
        return { ...proof, id: matches[0] }
      }
      if (matches.length > 1) {
        throw new Error(`Ambiguous short Cashu keyset ID ${rawId}`)
      }
      throw new Error(`Could not resolve short Cashu keyset ID ${rawId} on mint`)
    }
    return rawId === proof.id ? proof : { ...proof, id: rawId }
  })
}

function computeInputFeeSat(proofs: readonly CashuProof[], keyset: MintKeysetInfo): number {
  let totalPpk = 0
  for (const p of proofs) {
    const entry = keyset.allKeysets?.get(p.id.toLowerCase())
    totalPpk += entry ? entry.inputFeePpk : keyset.inputFeePpk
  }
  return totalPpk > 0 ? Math.ceil(totalPpk / 1000) : 0
}

function selectProofsForMinFunding(
  proofs: readonly CashuProof[],
  minFundingSat: number,
  keyset: MintKeysetInfo,
): { selected: CashuProof[]; unused: CashuProof[] } {
  const indexed = proofs.map((p, idx) => ({ p, idx }))
  // 1) Prefer the smallest single proof that covers minFundingSat + its own fee.
  const single = indexed
    .filter(({ p }) => p.amount - computeInputFeeSat([p], keyset) >= minFundingSat)
    .sort((a, b) => a.p.amount - b.p.amount)[0]
  if (single) {
    return {
      selected: [single.p],
      unused: indexed.filter((x) => x.idx !== single.idx).map((x) => x.p),
    }
  }
  // 2) Otherwise accumulate proofs from smallest to largest until net >= minFundingSat,
  //    then prune any redundant smaller proofs from largest down if still sufficient.
  const asc = [...indexed].sort((a, b) => a.p.amount - b.p.amount)
  const chosen: typeof asc = []
  for (const item of asc) {
    chosen.push(item)
    const sum = chosen.reduce((s, x) => s + x.p.amount, 0)
    const fee = computeInputFeeSat(
      chosen.map((x) => x.p),
      keyset,
    )
    if (sum - fee >= minFundingSat) break
  }
  // Prune unneeded proofs (largest removable first) to avoid overshooting.
  for (let i = chosen.length - 1; i >= 0; i--) {
    if (chosen.length <= 1) break
    const trial = chosen.filter((_, j) => j !== i)
    const sum = trial.reduce((s, x) => s + x.p.amount, 0)
    const fee = computeInputFeeSat(
      trial.map((x) => x.p),
      keyset,
    )
    if (sum - fee >= minFundingSat) {
      chosen.splice(i, 1)
    }
  }
  const chosenIdx = new Set(chosen.map((x) => x.idx))
  return {
    selected: indexed.filter((x) => chosenIdx.has(x.idx)).map((x) => x.p),
    unused: indexed.filter((x) => !chosenIdx.has(x.idx)).map((x) => x.p),
  }
}

function createRandomPlainOutputs(
  amountSat: number,
  keyset: MintKeysetInfo,
): Array<{ amount: number; secret: string; blindingScalar: bigint; blindedMessage: CashuBlindedMessage }> {
  const amts = splitOrderedAmounts(amountSat, keyset, 0)
  return amts.map((amount) => {
    const secretBytes = new Uint8Array(32)
    crypto.getRandomValues(secretBytes)
    const secret = bytesToHex(secretBytes)
    let blindingScalar: bigint | null = null
    for (let i = 0; i < 64 && blindingScalar === null; i++) {
      const rBytes = new Uint8Array(32)
      crypto.getRandomValues(rBytes)
      blindingScalar = parseValidScalar(rBytes)
    }
    if (blindingScalar === null) throw new Error('Failed to generate blinding scalar for change output')
    const B_ = blindMessage(UTF8.encode(secret), blindingScalar)
    return {
      amount,
      secret,
      blindingScalar,
      blindedMessage: { amount, id: keyset.keysetId, B_ },
    }
  })
}

function base64UrlDecode(input: string): Uint8Array {
  const padded = input.replace(/-/g, '+').replace(/_/g, '/') + '='.repeat((4 - (input.length % 4)) % 4)
  if (typeof Buffer !== 'undefined') {
    return new Uint8Array(Buffer.from(padded, 'base64'))
  }
  const bin = atob(padded)
  const out = new Uint8Array(bin.length)
  for (let i = 0; i < bin.length; i++) out[i] = bin.charCodeAt(i)
  return out
}

// Minimal CBOR decoder for Cashu v4 (`cashuB...`) tokens.
function decodeCbor(bytes: Uint8Array): unknown {
  let pos = 0
  const readUint = (info: number): number => {
    if (info < 24) return info
    if (info === 24) return bytes[pos++]
    if (info === 25) {
      const v = (bytes[pos] << 8) | bytes[pos + 1]
      pos += 2
      return v
    }
    if (info === 26) {
      const v = new DataView(bytes.buffer, bytes.byteOffset + pos, 4).getUint32(0)
      pos += 4
      return v
    }
    if (info === 27) {
      const hi = new DataView(bytes.buffer, bytes.byteOffset + pos, 4).getUint32(0)
      const lo = new DataView(bytes.buffer, bytes.byteOffset + pos + 4, 4).getUint32(0)
      pos += 8
      return hi * 2 ** 32 + lo
    }
    throw new Error(`Unsupported CBOR int info ${info}`)
  }
  const read = (): unknown => {
    const head = bytes[pos++]
    const major = head >> 5
    const info = head & 0x1f
    if (major === 0) return readUint(info)
    if (major === 1) return -1 - readUint(info)
    if (major === 2) {
      const len = readUint(info)
      const slice = bytes.subarray(pos, pos + len)
      pos += len
      return slice
    }
    if (major === 3) {
      const len = readUint(info)
      const slice = bytes.subarray(pos, pos + len)
      pos += len
      return new TextDecoder().decode(slice)
    }
    if (major === 4) {
      const len = readUint(info)
      const arr: unknown[] = []
      for (let i = 0; i < len; i++) arr.push(read())
      return arr
    }
    if (major === 5) {
      const len = readUint(info)
      const obj: Record<string, unknown> = {}
      for (let i = 0; i < len; i++) {
        const k = String(read())
        obj[k] = read()
      }
      return obj
    }
    if (major === 6) {
      readUint(info)
      return read()
    }
    if (major === 7) {
      if (info === 20) return false
      if (info === 21) return true
      if (info === 22) return null
      return undefined
    }
    throw new Error(`Unsupported CBOR major ${major}`)
  }
  return read()
}

export function decodeCashuToken(token: string): { mintUrl: string; unit: string; proofs: CashuProof[] } {
  const trimmed = token.trim()
  if (trimmed.startsWith('cashuA')) {
    const raw = base64UrlDecode(trimmed.slice(6))
    const parsed = JSON.parse(new TextDecoder().decode(raw)) as {
      token?: Array<{ mint: string; proofs: CashuProof[] }>
      unit?: string
    }
    const entry = parsed.token?.[0]
    if (!entry?.mint || !Array.isArray(entry.proofs) || !entry.proofs.length) {
      throw new Error('Invalid cashuA token')
    }
    return { mintUrl: entry.mint.replace(/\/+$/, ''), unit: parsed.unit ?? 'sat', proofs: entry.proofs }
  }
  if (trimmed.startsWith('cashuB')) {
    const raw = base64UrlDecode(trimmed.slice(6))
    const parsed = decodeCbor(raw) as {
      m?: string
      u?: string
      t?: Array<{ i: Uint8Array; p: Array<{ a: number; s: string; c: Uint8Array }> }>
    }
    if (!parsed?.m || !Array.isArray(parsed.t)) throw new Error('Invalid cashuB token')
    const proofs: CashuProof[] = []
    for (const group of parsed.t) {
      const id = bytesToHex(group.i)
      for (const p of group.p ?? []) {
        proofs.push({ amount: p.a, id, secret: p.s, C: bytesToHex(p.c) })
      }
    }
    if (!proofs.length) throw new Error('cashuB token contains no proofs')
    return { mintUrl: parsed.m.replace(/\/+$/, ''), unit: parsed.u ?? 'sat', proofs }
  }
  throw new Error('Unsupported Cashu token format (expected cashuA or cashuB)')
}

/**
 * Fund and open a Cashu Spilman v2 (`output_version: 2`) channel by swapping input proofs at the mint.
 */
export async function openSpilmanChannel(options: {
  mintUrl: string
  keyset: MintKeysetInfo
  inputProofs: readonly CashuProof[]
  senderSecretHex: string
  receiverPubkeyHex: string
  expiryTimestamp: number
  outputVersion?: 1 | 2
  maxCapacitySat?: number
  signal?: AbortSignal
}): Promise<OpenedSpilmanChannel> {
  const { keyset, inputProofs, senderSecretHex, receiverPubkeyHex, expiryTimestamp, signal } = options
  const mint = options.mintUrl.replace(/\/+$/, '')
  const senderPubkeyHex = bytesToHex(secp256k1.getPublicKey(hexToBytes(senderSecretHex), true))
  const channelSecretHex = computeChannelSecretHex(senderSecretHex, receiverPubkeyHex)

  const resolvedInputs = resolveInputProofKeysets(inputProofs, keyset)
  const fullInputValue = resolvedInputs.reduce((sum, p) => sum + p.amount, 0)
  const fullInputFee = computeInputFeeSat(resolvedInputs, keyset)
  const fullNetValue = fullInputValue - fullInputFee
  if (fullNetValue <= 0) {
    throw new Error('Input Cashu proofs do not cover mint swap fee')
  }

  let selectedInputs = resolvedInputs
  let unusedProofs: CashuProof[] = []
  let fundingTokenAmount = fullNetValue
  let changeAmount = 0

  if (options.maxCapacitySat && options.maxCapacitySat > 0) {
    const neededAfterStage1 = inverseValueAfterFees(options.maxCapacitySat, keyset, 0)
    const minFundingForCap = inverseValueAfterFees(neededAfterStage1, keyset, 0)
    if (fullNetValue > minFundingForCap) {
      const picked = selectProofsForMinFunding(resolvedInputs, minFundingForCap, keyset)
      const pickedValue = picked.selected.reduce((s, p) => s + p.amount, 0)
      const pickedFee = computeInputFeeSat(picked.selected, keyset)
      const pickedNet = pickedValue - pickedFee
      if (pickedNet >= minFundingForCap) {
        selectedInputs = picked.selected
        unusedProofs = picked.unused
        fundingTokenAmount = minFundingForCap
        changeAmount = pickedNet - minFundingForCap
      }
    }
  }

  const afterStage1 = valueAfterFees(fundingTokenAmount, keyset, 0)
  const availableCapacity = valueAfterFees(afterStage1, keyset, 0)
  const capacity = options.maxCapacitySat
    ? Math.min(availableCapacity, options.maxCapacitySat)
    : availableCapacity
  if (capacity <= 0) {
    throw new Error('Input Cashu proofs produce zero usable channel capacity after fees')
  }

  const setupTimestamp = Math.floor(Date.now() / 1000)
  const params: SpilmanChannelParams = {
    outputVersion: options.outputVersion ?? 2,
    mint,
    unit: keyset.unit,
    capacity,
    fundingTokenAmount,
    keysetId: keyset.keysetId,
    inputFeePpk: keyset.inputFeePpk,
    maximumAmount: 0,
    setupTimestamp,
    senderPubkeyHex,
    receiverPubkeyHex,
    expiryTimestamp,
    channelSecretHex,
    keyset,
  }

  const channelId = computeChannelId(params)
  const fundingOutputs = buildContextOutputs(params, channelId, 'funding', fundingTokenAmount)
  const changeOutputs = changeAmount > 0 ? createRandomPlainOutputs(changeAmount, keyset) : []
  const allBlindedMessages = [
    ...fundingOutputs.map((o) => o.blindedMessage),
    ...changeOutputs.map((o) => o.blindedMessage),
  ]

  const swapRes = await fetch(`${mint}/v1/swap`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({
      inputs: selectedInputs,
      outputs: allBlindedMessages,
    }),
    signal,
  })
  if (!swapRes.ok) {
    let mintHost = mint
    try {
      mintHost = new URL(mint).hostname
    } catch {
      /* Keep raw string. */
    }
    const detail = (await swapRes.text().catch(() => '')).trim().slice(0, 140)
    const retryAfterSecs = parseRetryAfterSecs(swapRes.headers.get('retry-after'))
    const msg =
      swapRes.status === 403 || swapRes.status === 429
        ? `${mintHost} blocked or rate-limited this connection (HTTP ${swapRes.status}).`
        : `${mintHost} /v1/swap failed (HTTP ${swapRes.status})${detail ? `: ${detail}` : ''}`
    if (swapRes.status === 403 || swapRes.status === 429 || swapRes.status >= 500) {
      deferMintRetry(mint, { error: msg, retryAfterSecs })
    }
    throw new Error(msg)
  }
  clearMintRetry(mint)
  const swapJson = (await swapRes.json()) as { signatures?: CashuBlindSignature[] }
  const sigs = swapJson.signatures ?? []
  if (sigs.length !== allBlindedMessages.length) {
    throw new Error('Mint /v1/swap returned unexpected signature count')
  }

  const unblindList = (
    outs: ReadonlyArray<{ amount: number; secret: string; blindingScalar: bigint }>,
    sigSlice: readonly CashuBlindSignature[],
  ): CashuProof[] =>
    sigSlice.map((sig, i) => {
      const out = outs[i]
      const mintKey = keyset.keys.get(out.amount)
      if (!mintKey) throw new Error(`Missing mint pubkey for amount ${out.amount}`)
      const C = unblindSignature(sig.C_, out.blindingScalar, mintKey)
      const proof: CashuProof = {
        C,
        amount: out.amount,
        ...(sig.dleq
          ? {
              dleq: {
                e: sig.dleq.e,
                r: bytesToHex(bigIntToBytes32(out.blindingScalar)),
                s: sig.dleq.s,
              },
            }
          : {}),
        id: keyset.keysetId,
        secret: out.secret,
      }
      return proof
    })

  const fundingProofs = unblindList(fundingOutputs, sigs.slice(0, fundingOutputs.length))
  const mintedChangeProofs = unblindList(changeOutputs, sigs.slice(fundingOutputs.length))
  const changeProofs = [...unusedProofs, ...mintedChangeProofs]

  const paramsWire = serializeChannelParamsWire(params)

  return {
    channelId,
    params,
    paramsWire,
    fundingProofs,
    changeProofs,
    senderSecretHex,
    signBalance(balance: number, includeFunding: boolean): CashuSpilmanPaymentWire {
      const signature = signCommitmentBalance(params, channelId, fundingProofs, senderSecretHex, balance)
      const payment: CashuSpilmanPaymentWire = {
        channel_id: channelId,
        balance,
        signature,
      }
      if (includeFunding) {
        payment.params = paramsWire
        payment.funding_proofs = fundingProofs
      }
      return payment
    },
    toReclaimRecord(lastPaidSat: number, closedAt?: number): SpilmanReclaimRecord {
      return {
        version: 1,
        mintUrl: mint,
        unit: keyset.unit,
        outputVersion: params.outputVersion,
        channelId,
        capacity: params.capacity,
        fundingTokenAmount: params.fundingTokenAmount,
        keysetId: keyset.keysetId,
        inputFeePpk: keyset.inputFeePpk,
        maximumAmount: params.maximumAmount,
        setupTimestamp: params.setupTimestamp,
        senderPubkeyHex: params.senderPubkeyHex,
        receiverPubkeyHex: params.receiverPubkeyHex,
        expiryTimestamp: params.expiryTimestamp,
        channelSecretHex: params.channelSecretHex,
        senderSecretHex,
        fundingProofs,
        lastPaidSat,
        keysetAmountsDesc: [...keyset.amountsDesc],
        ...(closedAt ? { closedAt } : {}),
      }
    },
  }
}

const DEFAULT_POWER_OF_TWO_AMOUNTS_DESC: number[] = Array.from({ length: 24 }, (_, i) => 1 << (23 - i))

/**
 * Reconstructs a live `OpenedSpilmanChannel` from a persisted `SpilmanReclaimRecord` completely
 * offline (zero Cashu mint HTTP requests!) so page refreshes & reconnects reuse open channels.
 */
export function restoreSpilmanChannel(record: SpilmanReclaimRecord): OpenedSpilmanChannel {
  const amountsDesc =
    record.keysetAmountsDesc && record.keysetAmountsDesc.length > 0
      ? [...record.keysetAmountsDesc].sort((a, b) => b - a)
      : DEFAULT_POWER_OF_TWO_AMOUNTS_DESC
  const keyset: MintKeysetInfo = {
    keysetId: record.keysetId,
    unit: record.unit,
    inputFeePpk: record.inputFeePpk,
    keys: new Map(),
    amountsDesc,
  }
  const params: SpilmanChannelParams = {
    outputVersion: record.outputVersion,
    mint: record.mintUrl.replace(/\/+$/, ''),
    unit: record.unit,
    capacity: record.capacity,
    fundingTokenAmount: record.fundingTokenAmount,
    keysetId: record.keysetId,
    inputFeePpk: record.inputFeePpk,
    maximumAmount: record.maximumAmount,
    setupTimestamp: record.setupTimestamp,
    senderPubkeyHex: record.senderPubkeyHex,
    receiverPubkeyHex: record.receiverPubkeyHex,
    expiryTimestamp: record.expiryTimestamp,
    channelSecretHex: record.channelSecretHex,
    keyset,
  }
  const channelId = record.channelId
  const paramsWire = serializeChannelParamsWire(params)
  const fundingProofs = record.fundingProofs
  const senderSecretHex = record.senderSecretHex

  return {
    channelId,
    params,
    paramsWire,
    fundingProofs,
    changeProofs: [],
    senderSecretHex,
    signBalance(balance: number, includeFunding: boolean): CashuSpilmanPaymentWire {
      const signature = signCommitmentBalance(params, channelId, fundingProofs, senderSecretHex, balance)
      const payment: CashuSpilmanPaymentWire = {
        channel_id: channelId,
        balance,
        signature,
      }
      if (includeFunding) {
        payment.params = paramsWire
        payment.funding_proofs = fundingProofs
      }
      return payment
    },
    toReclaimRecord(lastPaidSat: number, closedAt?: number): SpilmanReclaimRecord {
      return {
        ...record,
        lastPaidSat,
        keysetAmountsDesc: [...amountsDesc],
        ...(closedAt ? { closedAt } : {}),
      }
    },
  }
}

export interface SpilmanReclaimResult {
  status: 'reclaimed' | 'not-settled-yet' | 'nothing-to-reclaim' | 'already-spent'
  proofs: CashuProof[]
  amountSat: number
  token?: string
}

async function fetchMintKeysetById(
  mintUrl: string,
  keysetId: string,
  fallbackInputFeePpk: number,
  signal?: AbortSignal,
): Promise<MintKeysetInfo> {
  const base = mintUrl.replace(/\/+$/, '')
  const active = await fetchMintActiveSatKeyset(base, signal)
  if (active.keysetId === keysetId.toLowerCase()) return active
  const keysRes = await fetchMintJson(`${base}/v1/keys/${encodeURIComponent(keysetId)}`, signal)
  if (!keysRes.ok) return active
  const keysJson = (await keysRes.json()) as {
    keysets?: Array<{ id: string; unit: string; keys: Record<string, string> }>
  }
  const match = (keysJson.keysets ?? []).find((k) => k.id.toLowerCase() === keysetId.toLowerCase()) ?? keysJson.keysets?.[0]
  if (!match?.keys) return active
  const keys = new Map<number, string>()
  for (const [amtStr, pub] of Object.entries(match.keys)) {
    const amt = Number(amtStr)
    if (Number.isSafeInteger(amt) && amt > 0 && typeof pub === 'string') {
      keys.set(amt, pub.toLowerCase())
    }
  }
  return {
    keysetId: keysetId.toLowerCase(),
    unit: match.unit ?? 'sat',
    inputFeePpk: active.allKeysets?.get(keysetId.toLowerCase())?.inputFeePpk ?? fallbackInputFeePpk,
    keys,
    amountsDesc: [...keys.keys()].sort((a, b) => b - a),
    allKeysets: active.allKeysets,
  }
}

/**
 * Reclaim the buyer's unspent stage-2 change proofs after the seller settles a Spilman
 * channel (`cooperative_close`), using NUT-09 `/v1/restore` + stage-2 P2BK signing -> plain unlocked proofs.
 */
export async function reclaimSpilmanSenderChange(
  record: SpilmanReclaimRecord,
  options: { keyset?: MintKeysetInfo; activeKeyset?: MintKeysetInfo; signal?: AbortSignal } = {},
): Promise<SpilmanReclaimResult> {
  const mint = record.mintUrl.replace(/\/+$/, '')
  const channelKeyset =
    options.keyset ??
    (await fetchMintKeysetById(mint, record.keysetId, record.inputFeePpk, options.signal))
  const outputKeyset =
    options.activeKeyset ??
    (channelKeyset.allKeysets?.get(channelKeyset.keysetId)?.active !== false
      ? channelKeyset
      : await fetchMintActiveSatKeyset(mint, options.signal))

  const params: SpilmanChannelParams = {
    outputVersion: record.outputVersion,
    mint,
    unit: record.unit,
    capacity: record.capacity,
    fundingTokenAmount: record.fundingTokenAmount,
    keysetId: channelKeyset.keysetId,
    inputFeePpk: record.inputFeePpk,
    maximumAmount: record.maximumAmount,
    setupTimestamp: record.setupTimestamp,
    senderPubkeyHex: record.senderPubkeyHex,
    receiverPubkeyHex: record.receiverPubkeyHex,
    expiryTimestamp: record.expiryTimestamp,
    channelSecretHex: record.channelSecretHex,
    keyset: channelKeyset,
  }

  const afterStage1 = valueAfterFees(params.fundingTokenAmount, channelKeyset, params.maximumAmount)
  const receiverNominal = inverseValueAfterFees(
    Math.min(record.capacity, Math.max(0, record.lastPaidSat)),
    channelKeyset,
    params.maximumAmount,
  )
  const senderNominal = Math.max(0, afterStage1 - receiverNominal)
  if (senderNominal <= 0) {
    return { status: 'nothing-to-reclaim', proofs: [], amountSat: 0 }
  }

  const senderOutputs = buildContextOutputs(params, record.channelId, 'sender', senderNominal)
  const restoreRes = await fetch(`${mint}/v1/restore`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({
      outputs: senderOutputs.map((o) => o.blindedMessage),
    }),
    signal: options.signal,
  })
  if (!restoreRes.ok) {
    throw new Error(`Mint /v1/restore failed (${restoreRes.status}): ${await restoreRes.text()}`)
  }
  const restoreJson = (await restoreRes.json()) as {
    outputs?: Array<{ B_: string; amount: number; id: string }>
    signatures?: CashuBlindSignature[]
  }
  const restoredOutputs = restoreJson.outputs ?? []
  const restoredSigs = restoreJson.signatures ?? []
  if (!restoredSigs.length) {
    return { status: 'not-settled-yet', proofs: [], amountSat: 0 }
  }

  const byB_ = new Map(senderOutputs.map((o) => [o.blindedMessage.B_.toLowerCase(), o]))
  const signedInputs: CashuProof[] = []
  for (let i = 0; i < restoredSigs.length; i++) {
    const sig = restoredSigs[i]
    const bKey = restoredOutputs[i]?.B_?.toLowerCase()
    const out = (bKey ? byB_.get(bKey) : undefined) ?? senderOutputs[i]
    if (!out) continue
    const sigKeyset =
      sig.id.toLowerCase() === channelKeyset.keysetId
        ? channelKeyset
        : await fetchMintKeysetById(mint, sig.id, 0, options.signal)
    const mintKey = sigKeyset.keys.get(out.amount)
    if (!mintKey) continue
    const C = unblindSignature(sig.C_, out.blindingScalar, mintKey)
    const tweak = deriveStage2TweakScalar(params, record.channelId, 'sender', out.amount, out.index)
    const p2pkSig = signWithTweakedKeyHex(record.senderSecretHex, sha256(UTF8.encode(out.secret)), tweak)
    signedInputs.push({
      C,
      amount: out.amount,
      id: sigKeyset.keysetId,
      secret: out.secret,
      witness: JSON.stringify({ signatures: [p2pkSig] }),
    })
  }
  if (!signedInputs.length) {
    return { status: 'not-settled-yet', proofs: [], amountSat: 0 }
  }

  const grossSat = signedInputs.reduce((s, p) => s + p.amount, 0)
  const feeSat = computeInputFeeSat(signedInputs, outputKeyset)
  const netSat = grossSat - feeSat
  if (netSat <= 0) {
    return { status: 'nothing-to-reclaim', proofs: [], amountSat: 0 }
  }

  const plainOuts = createRandomPlainOutputs(netSat, outputKeyset)
  const swapRes = await fetch(`${mint}/v1/swap`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({
      inputs: signedInputs,
      outputs: plainOuts.map((o) => o.blindedMessage),
    }),
    signal: options.signal,
  })
  if (!swapRes.ok) {
    const errText = await swapRes.text()
    if (/already spent|token already spent/i.test(errText)) {
      return { status: 'already-spent', proofs: [], amountSat: 0 }
    }
    throw new Error(`Mint reclaim /v1/swap failed (${swapRes.status}): ${errText}`)
  }
  const swapJson = (await swapRes.json()) as { signatures?: CashuBlindSignature[] }
  const sigs = swapJson.signatures ?? []
  if (sigs.length !== plainOuts.length) {
    throw new Error('Mint reclaim /v1/swap returned unexpected signature count')
  }
  const proofs: CashuProof[] = sigs.map((sig, i) => {
    const out = plainOuts[i]
    const mintKey = outputKeyset.keys.get(out.amount)
    if (!mintKey) throw new Error(`Missing mint pubkey for amount ${out.amount}`)
    return {
      C: unblindSignature(sig.C_, out.blindingScalar, mintKey),
      amount: out.amount,
      id: outputKeyset.keysetId,
      secret: out.secret,
    }
  })
  return {
    status: 'reclaimed',
    proofs,
    amountSat: netSat,
    token: encodeCashuToken(mint, proofs, outputKeyset.unit),
  }
}

/**
 * Unilaterally refund an unsettled Spilman channel after `expiryTimestamp` using the
 * 1-of-1 `sender_stage1_refund` P2PK locktime path.
 */
export async function refundExpiredSpilmanChannel(
  record: SpilmanReclaimRecord,
  options: { activeKeyset?: MintKeysetInfo; signal?: AbortSignal } = {},
): Promise<SpilmanReclaimResult> {
  const nowSec = Math.floor(Date.now() / 1000)
  if (nowSec <= record.expiryTimestamp) {
    return { status: 'not-settled-yet', proofs: [], amountSat: 0 }
  }
  const mint = record.mintUrl.replace(/\/+$/, '')
  const outputKeyset = options.activeKeyset ?? (await fetchMintActiveSatKeyset(mint, options.signal))
  const params: SpilmanChannelParams = {
    outputVersion: record.outputVersion,
    mint,
    unit: record.unit,
    capacity: record.capacity,
    fundingTokenAmount: record.fundingTokenAmount,
    keysetId: record.keysetId,
    inputFeePpk: record.inputFeePpk,
    maximumAmount: record.maximumAmount,
    setupTimestamp: record.setupTimestamp,
    senderPubkeyHex: record.senderPubkeyHex,
    receiverPubkeyHex: record.receiverPubkeyHex,
    expiryTimestamp: record.expiryTimestamp,
    channelSecretHex: record.channelSecretHex,
    keyset: outputKeyset,
  }

  const grossSat = record.fundingProofs.reduce((s, p) => s + p.amount, 0)
  const feeSat = computeInputFeeSat(record.fundingProofs, outputKeyset)
  const netSat = grossSat - feeSat
  if (netSat <= 0) return { status: 'nothing-to-reclaim', proofs: [], amountSat: 0 }

  const plainOuts = createRandomPlainOutputs(netSat, outputKeyset)
  const tweak = deriveStage1BlindingScalar(params, record.channelId, 'sender_stage1_refund')

  let currentMsg = ''
  let nutshell020Msg = ''
  for (const p of record.fundingProofs) {
    currentMsg += p.secret + p.C
    nutshell020Msg += p.secret
  }
  for (const o of plainOuts) {
    currentMsg += String(o.amount) + o.blindedMessage.B_
    nutshell020Msg += o.blindedMessage.B_
  }

  for (const digest of [sha256(UTF8.encode(currentMsg)), sha256(UTF8.encode(nutshell020Msg))]) {
    const sig = signWithTweakedKeyHex(record.senderSecretHex, digest, tweak)
    const inputs = record.fundingProofs.map((p, idx) =>
      idx === 0 ? { ...p, witness: JSON.stringify({ signatures: [sig] }) } : p,
    )
    const swapRes = await fetch(`${mint}/v1/swap`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ inputs, outputs: plainOuts.map((o) => o.blindedMessage) }),
      signal: options.signal,
    })
    if (swapRes.ok) {
      const swapJson = (await swapRes.json()) as { signatures?: CashuBlindSignature[] }
      const sigs = swapJson.signatures ?? []
      if (sigs.length !== plainOuts.length) continue
      const proofs: CashuProof[] = sigs.map((s, i) => {
        const out = plainOuts[i]
        const mintKey = outputKeyset.keys.get(out.amount)
        if (!mintKey) throw new Error(`Missing mint pubkey for amount ${out.amount}`)
        return {
          C: unblindSignature(s.C_, out.blindingScalar, mintKey),
          amount: out.amount,
          id: outputKeyset.keysetId,
          secret: out.secret,
        }
      })
      return {
        status: 'reclaimed',
        proofs,
        amountSat: netSat,
        token: encodeCashuToken(mint, proofs, outputKeyset.unit),
      }
    }
    const errText = await swapRes.text()
    if (/already spent|token already spent/i.test(errText)) {
      return { status: 'already-spent', proofs: [], amountSat: 0 }
    }
  }
  return { status: 'not-settled-yet', proofs: [], amountSat: 0 }
}
