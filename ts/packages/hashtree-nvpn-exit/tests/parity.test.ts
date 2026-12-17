import { describe, expect, it } from 'vitest'
import { finalizeEvent, generateSecretKey, getPublicKey } from 'nostr-tools/pure'
import {
  aggregateExitRatings,
  channelHasRemainingCapacity,
  channelNeedsRenewal,
  channelRoutingExpiresAtUnix,
  computeChannelId,
  computeChannelSecretHex,
  findReusableSpilmanChannel,
  offerTermsWorsened,
  paidRouteCollectionAfterSecs,
  parseRetryAfterSecs,
  rankAutomaticExitOffers,
  RATING_FACT_KIND,
  recommendedChannelCapacitySat,
  restoreSpilmanChannel,
  type LocalExitHealthRecord,
  type MintRetryRecord,
  type PaidExitOffer,
  type SpilmanChannelRecord,
} from '../src/index.js'

const SENDER_SK = '0000000000000000000000000000000000000000000000000000000000000001'
const SENDER_PK = '0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798'
const RECV_PK = '02c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5'

function makeOffer(overrides: Partial<PaidExitOffer> & { sellerPubkey: string }): PaidExitOffer {
  const now = 1_700_000_000
  return {
    offerId: overrides.offerId ?? `exit-${overrides.sellerPubkey.slice(0, 6)}`,
    sellerPubkey: overrides.sellerPubkey,
    sellerNpub: overrides.sellerNpub ?? `npub1${overrides.sellerPubkey.slice(0, 12)}`,
    receiverPubkeyHex: RECV_PK,
    version: '5',
    outputVersion: 2,
    priceMsatPerGb: overrides.priceMsatPerGb ?? 20_000,
    maxChannelCapacitySat: 1000,
    channelExpirySecs: 86_400,
    freeProbeUnits: 0,
    graceUnits: 262_144,
    mints: overrides.mints ?? ['https://mint.example'],
    country: overrides.country ?? 'IE',
    networkClass: 'datacenter',
    expiresAt: now + 3600,
    createdAt: now,
  }
}

describe('@hashtree/nvpn-exit Rust <-> TS parity & nostr-vpn invariants', () => {
  it('matches Rust hashtree-nvpn-exit Spilman v2 channel_secret_hex and channel_id bit-for-bit', () => {
    const secret = computeChannelSecretHex(SENDER_SK, RECV_PK)
    expect(secret).toBe('1f5ebc03195cd09bb7595e34cac1f67d5569f6d6c565663879462a5e8580cd24')

    const channelId = computeChannelId({
      outputVersion: 2,
      mint: 'https://mint.example',
      unit: 'sat',
      capacity: 16,
      fundingTokenAmount: 16,
      keysetId: '009a1f293253e41e',
      inputFeePpk: 0,
      maximumAmount: 64,
      setupTimestamp: 1_700_000_000,
      senderPubkeyHex: SENDER_PK,
      receiverPubkeyHex: RECV_PK,
      expiryTimestamp: 1_700_086_400,
      channelSecretHex: secret,
      keyset: {
        keysetId: '009a1f293253e41e',
        unit: 'sat',
        inputFeePpk: 0,
        keys: new Map(),
        amountsDesc: [64, 32, 16, 8, 4, 2, 1],
      },
    })
    expect(channelId).toBe('ed24eaff139c71698ff4dae8021833c7cbad3d582ffc6c5583ffd3a0bcdf1474')

    const record: SpilmanChannelRecord = {
      version: 1,
      mintUrl: 'https://mint.example',
      unit: 'sat',
      outputVersion: 2,
      channelId,
      capacity: 16,
      fundingTokenAmount: 16,
      keysetId: '009a1f293253e41e',
      inputFeePpk: 0,
      maximumAmount: 64,
      setupTimestamp: 1_700_000_000,
      senderPubkeyHex: SENDER_PK,
      receiverPubkeyHex: RECV_PK,
      expiryTimestamp: 1_700_086_400,
      channelSecretHex: secret,
      senderSecretHex: SENDER_SK,
      fundingProofs: [
        {
          C: SENDER_PK,
          amount: 16,
          id: '009a1f293253e41e',
          secret: `["P2PK",{"nonce":"deadbeef","data":"${SENDER_PK}"}]`,
        },
      ],
      lastPaidSat: 1,
      sellerPubkey: 'c'.repeat(64),
      offerId: 'sg-1',
      keysetAmountsDesc: [64, 32, 16, 8, 4, 2, 1],
    }

    const restored = restoreSpilmanChannel(record)
    expect(restored.channelId).toBe(channelId)
    const pay = restored.signBalance(5, false)
    expect(pay.channel_id).toBe(channelId)
    expect(pay.signature).toMatch(/^sigall-compat-v1:[0-9a-f]{128}:[0-9a-f]{128}$/)
  })

  it('matches Rust & nostr-vpn collection deadline, 50% renewal, sizing, health & WoT boundaries', () => {
    const start = 1_000_000
    const hour = 3_600
    expect(paidRouteCollectionAfterSecs(24 * hour)).toBe(12 * hour)
    expect(paidRouteCollectionAfterSecs(48 * hour)).toBe(12 * hour)
    expect(paidRouteCollectionAfterSecs(hour)).toBe(hour / 2)
    expect(paidRouteCollectionAfterSecs(1)).toBe(0)
    expect(parseRetryAfterSecs('45')).toBe(45)

    const terms = {
      priceMsatPerGb: 20_000,
      freeProbeUnits: 0,
      graceUnits: 262_144,
      channelExpirySecs: 86_400,
    }
    const rec: SpilmanChannelRecord = {
      version: 1,
      mintUrl: 'https://mint.example',
      unit: 'sat',
      outputVersion: 2,
      channelId: 'ch-test',
      capacity: 10,
      fundingTokenAmount: 10,
      keysetId: '009a1f293253e41e',
      inputFeePpk: 0,
      maximumAmount: 64,
      setupTimestamp: start,
      senderPubkeyHex: SENDER_PK,
      receiverPubkeyHex: RECV_PK,
      expiryTimestamp: start + 24 * hour,
      channelSecretHex: '11'.repeat(32),
      senderSecretHex: SENDER_SK,
      fundingProofs: [{ C: SENDER_PK, amount: 10, id: '009a1f293253e41e', secret: 's' }],
      lastPaidSat: 1,
      sellerPubkey: 'c'.repeat(64),
      offerId: 'sg-1',
      acceptedTerms: terms,
    }
    expect(channelRoutingExpiresAtUnix(rec)).toBe(start + 12 * hour)
    expect(channelHasRemainingCapacity(rec)).toBe(true)
    expect(channelNeedsRenewal(rec, 250_000_000, start + 100)).toBe(true)
    expect(channelNeedsRenewal(rec, 0, start + 12 * hour - 60)).toBe(true)
    expect(offerTermsWorsened(terms, { ...terms, priceMsatPerGb: 25_000 })).toBe(true)
    expect(
      findReusableSpilmanChannel(
        { sellerPubkey: 'c'.repeat(64), offerId: 'sg-1', receiverPubkeyHex: RECV_PK, outputVersion: 2 },
        [rec],
        start + 12 * hour,
      ),
    ).toBeNull()

    expect(
      recommendedChannelCapacitySat(makeOffer({ sellerPubkey: 'a'.repeat(64), priceMsatPerGb: 100_000 }), {
        recentChannels: [],
        nowSec: start + 1000,
      }),
    ).toBe(11)

    const failed = makeOffer({ sellerPubkey: '1'.repeat(64), country: 'US', priceMsatPerGb: 10_000 })
    const usable = makeOffer({ sellerPubkey: '2'.repeat(64), country: 'SG', priceMsatPerGb: 100_000 })
    const localHealth = new Map<string, LocalExitHealthRecord>([
      [failed.sellerPubkey, { sellerPubkey: failed.sellerPubkey, usable: false, consecutiveFailures: 1, successCount: 0, lastSuccessAt: 0, lastFailedAt: start }],
      [usable.sellerPubkey, { sellerPubkey: usable.sellerPubkey, usable: true, consecutiveFailures: 0, successCount: 2, lastSuccessAt: start, lastFailedAt: 0 }],
    ])
    const cooling = new Map<string, MintRetryRecord>()
    const ranked = rankAutomaticExitOffers([failed, usable], { localHealth, coolingDownMints: cooling, nowMs: start * 1000 })
    expect(ranked[0].sellerPubkey).toBe(usable.sellerPubkey)

    const trustedSk = generateSecretKey()
    const sybilSk = generateSecretKey()
    const subject = '4'.repeat(64)
    const trustedEv = finalizeEvent(
      { kind: RATING_FACT_KIND, created_at: start, tags: [['scope', 'vpn.exit'], ['p', subject], ['rating', '-50']], content: '' },
      trustedSk,
    )
    const sybilEv = finalizeEvent(
      { kind: RATING_FACT_KIND, created_at: start, tags: [['scope', 'vpn.exit'], ['p', subject], ['rating', '100']], content: '' },
      sybilSk,
    )
    const agg = aggregateExitRatings([trustedEv, sybilEv], start + 5, undefined, new Set([getPublicKey(trustedSk)]))
    expect(agg.get(subject)?.score).toBe(-50)
    expect(agg.get(subject)?.authors).toBe(1)
  })
})
