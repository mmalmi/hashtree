import { describe, expect, it } from 'vitest'
import { bytesToHex } from '@noble/hashes/utils.js'
import {
  BridgeTamperError,
  computeFilesDownloadProgress,
  computeHybridTorrentForBlobs,
  fetchVerifiedV2Info,
  parseInfoDict,
  readV2FileRange,
  storeV2FileBlobs,
  storeV2Info,
  type RawBlobStore,
} from '../src/index.js'

function makeMemoryBlobStore(): RawBlobStore {
  const map = new Map<string, Uint8Array>()
  return {
    async get(hash: Uint8Array) {
      return map.get(bytesToHex(hash)) ?? null
    },
    async put(hash: Uint8Array, data: Uint8Array) {
      map.set(bytesToHex(hash), data.slice())
      return true
    },
  }
}

describe('@hashtree/bittorrent Rust <-> TS parity & raw-blob BEP 52 bridge', () => {
  it('matches Rust hashtree-bittorrent BEP 52 pieces_root bit-for-bit and round-trips through raw blobs', async () => {
    const payload = new Uint8Array(40_000)
    for (let i = 0; i < payload.length; i++) payload[i] = (i * 31 + 7) & 0xff

    const hybrid = await computeHybridTorrentForBlobs(
      'interop-fixture',
      [{ path: 'sample.bin', blob: new Blob([payload]) }],
      { pieceLength: 32_768 },
    )
    expect(hybrid.infoHashV2).toBe('a35d19e6af2e73c94106316037fd00c1fb4acd0d595cf403d3c2b7f659b2daa3')

    const parsed = parseInfoDict(hybrid.infoBytes)
    const piecesRoot = parsed.files[0].piecesRoot!
    expect(bytesToHex(piecesRoot)).toBe(
      'd114609b8e5818457eb191b9d5cd087c08a8b55885270a86c83bbb450afcd0e8',
    )

    const store = makeMemoryBlobStore()
    const infoV2 = await storeV2Info(store, hybrid.infoBytes, hybrid.infoHashV2)
    expect(infoV2).toBe(hybrid.infoHashV2)

    const fetchedInfo = await fetchVerifiedV2Info(store, infoV2)
    expect(fetchedInfo?.meta.files[0].length).toBe(40_000)

    const storedRoot = await storeV2FileBlobs(store, payload, piecesRoot)
    expect(bytesToHex(storedRoot)).toBe(bytesToHex(piecesRoot))

    // Read arbitrary cross-16KiB-boundary slice and verify byte-for-byte equality
    const slice = await readV2FileRange(store, piecesRoot, payload.length, 15_000, 35_000)
    expect(slice).not.toBeNull()
    expect(slice!.byteLength).toBe(20_001)
    expect(slice).toEqual(payload.subarray(15_000, 35_001))

    // Tampering a stored blob must fail with BridgeTamperError
    const badStore: RawBlobStore = {
      async get(h) {
        const b = await store.get(h)
        if (!b) return null
        const copy = b.slice()
        copy[0] ^= 0xff
        return copy
      },
      put: store.put,
    }
    await expect(readV2FileRange(badStore, piecesRoot, payload.length, 0, 100)).rejects.toThrow(
      BridgeTamperError,
    )
  })

  it('computes qBittorrent-style segmented per-file progress bars accurately', () => {
    const prog = computeFilesDownloadProgress({
      files: [{ index: 0, path: 'video.mkv', length: 65_536, offset: 0 }],
      pieceLength: 16_384,
      totalLength: 65_536,
      verifiedPieces: new Set([0, 3]),
      segmentCount: 4,
    })
    const video = prog.get('video.mkv')!
    expect(video.percent).toBe(50)
    expect(video.segments).toEqual([2, 0, 0, 2])
  })
})
