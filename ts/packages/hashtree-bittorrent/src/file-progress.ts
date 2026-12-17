/**
 * Pure, dependency-free helper for computing qBittorrent-style per-file download
 * progress and segmented piece-map bars from torrent file spans + piece sets.
 */

export interface FileProgressSpan {
  index: number
  path: string
  length: number
  offset: number
}

export interface InProgressPieceFraction {
  pieceIndex: number
  /** Received bytes within this piece (0 .. pieceByteLength). */
  receivedBytes: number
}

/**
 * Bucket state for segmented piece-map bars:
 * 0 = missing, 1 = partial / downloading, 2 = verified / cached
 */
export type SegmentState = 0 | 1 | 2

export interface FileDownloadProgress {
  fileIndex: number
  path: string
  downloadedBytes: number
  totalBytes: number
  /** Rounded percentage 0..100. */
  percent: number
  /** Compact segmented bar (default 28 buckets) showing which regions are downloaded. */
  segments: SegmentState[]
}

const DEFAULT_SEGMENTS = 28

export function pieceByteLengthFor(pieceIndex: number, pieceLength: number, totalLength: number): number {
  if (pieceLength <= 0 || totalLength <= 0 || pieceIndex < 0) return 0
  const start = pieceIndex * pieceLength
  if (start >= totalLength) return 0
  return Math.min(pieceLength, totalLength - start)
}

export function computeVerifiedBytesFromPieceSet(
  verifiedPieces: Iterable<number>,
  pieceLength: number,
  totalLength: number,
): number {
  if (pieceLength <= 0 || totalLength <= 0) return 0
  let total = 0
  for (const p of verifiedPieces) {
    total += pieceByteLengthFor(p, pieceLength, totalLength)
  }
  return Math.min(totalLength, total)
}

/**
 * Computes exact per-file downloaded bytes + segmented qBittorrent-style piece bars
 * in O(files * (piecesInRange or segments)) without touching piece payloads.
 */
export function computeFilesDownloadProgress(input: {
  files: readonly FileProgressSpan[]
  pieceLength: number
  totalLength: number
  verifiedPieces: ReadonlySet<number>
  inProgress?: ReadonlyMap<number, number> // pieceIndex -> receivedBytes
  segmentCount?: number
}): Map<string, FileDownloadProgress> {
  const out = new Map<string, FileDownloadProgress>()
  const { files, pieceLength, totalLength, verifiedPieces, inProgress } = input
  if (pieceLength <= 0 || !files.length) return out
  const numSegments = Math.max(4, Math.min(64, input.segmentCount ?? DEFAULT_SEGMENTS))

  const hasAnyPiece = verifiedPieces.size > 0 || Boolean(inProgress && inProgress.size > 0)
  if (!hasAnyPiece) return out

  for (const file of files) {
    const key = file.path.toLowerCase()
    if (file.length <= 0) {
      out.set(key, {
        fileIndex: file.index,
        path: file.path,
        downloadedBytes: 0,
        totalBytes: 0,
        percent: 100,
        segments: Array<SegmentState>(numSegments).fill(2),
      })
      continue
    }

    const fileStart = file.offset
    const fileEnd = file.offset + file.length
    const firstPiece = Math.floor(fileStart / pieceLength)
    const lastPiece = Math.floor((fileEnd - 1) / pieceLength)
    const spanPieces = lastPiece - firstPiece + 1

    let downloadedBytes = 0
    // Fast path: iterate the smaller of (file piece span) vs (active piece sets)
    if (spanPieces <= verifiedPieces.size + (inProgress?.size ?? 0) + 16) {
      for (let p = firstPiece; p <= lastPiece; p++) {
        const pStart = p * pieceLength
        const pLen = pieceByteLengthFor(p, pieceLength, totalLength)
        const ovStart = Math.max(fileStart, pStart)
        const ovEnd = Math.min(fileEnd, pStart + pLen)
        const overlap = Math.max(0, ovEnd - ovStart)
        if (overlap === 0) continue
        if (verifiedPieces.has(p)) {
          downloadedBytes += overlap
        } else if (inProgress) {
          const got = inProgress.get(p) ?? 0
          if (got > 0 && pLen > 0) {
            downloadedBytes += Math.min(overlap, Math.round((got / pLen) * overlap))
          }
        }
      }
    } else {
      for (const p of verifiedPieces) {
        if (p < firstPiece || p > lastPiece) continue
        const pStart = p * pieceLength
        const pLen = pieceByteLengthFor(p, pieceLength, totalLength)
        const overlap = Math.max(0, Math.min(fileEnd, pStart + pLen) - Math.max(fileStart, pStart))
        downloadedBytes += overlap
      }
      if (inProgress) {
        for (const [p, got] of inProgress) {
          if (p < firstPiece || p > lastPiece || verifiedPieces.has(p) || got <= 0) continue
          const pStart = p * pieceLength
          const pLen = pieceByteLengthFor(p, pieceLength, totalLength)
          const overlap = Math.max(0, Math.min(fileEnd, pStart + pLen) - Math.max(fileStart, pStart))
          if (overlap > 0 && pLen > 0) {
            downloadedBytes += Math.min(overlap, Math.round((got / pLen) * overlap))
          }
        }
      }
    }

    downloadedBytes = Math.min(file.length, downloadedBytes)
    if (downloadedBytes === 0 && (!inProgress || inProgress.size === 0)) {
      continue
    }

    const segments: SegmentState[] = new Array(numSegments).fill(0)
    let anySegmentLit = false
    for (let s = 0; s < numSegments; s++) {
      const segStart = fileStart + Math.floor((s * file.length) / numSegments)
      const segEnd = fileStart + Math.max(segStart - fileStart + 1, Math.floor(((s + 1) * file.length) / numSegments))
      const segFirstP = Math.floor(segStart / pieceLength)
      const segLastP = Math.floor((segEnd - 1) / pieceLength)
      const segPieceCount = segLastP - segFirstP + 1
      let verifiedCount = 0
      let partial = false
      if (segPieceCount <= 64) {
        for (let p = segFirstP; p <= segLastP; p++) {
          if (verifiedPieces.has(p)) {
            verifiedCount++
          } else if (inProgress && (inProgress.get(p) ?? 0) > 0) {
            partial = true
          }
        }
      } else {
        for (const p of verifiedPieces) {
          if (p >= segFirstP && p <= segLastP) verifiedCount++
        }
        if (inProgress) {
          for (const [p, got] of inProgress) {
            if (p >= segFirstP && p <= segLastP && got > 0) {
              partial = true
              break
            }
          }
        }
      }
      if (verifiedCount === segPieceCount && segPieceCount > 0) {
        segments[s] = 2
        anySegmentLit = true
      } else if (verifiedCount > 0 || partial) {
        segments[s] = 1
        anySegmentLit = true
      }
    }

    if (!anySegmentLit && downloadedBytes === 0) continue

    const percent =
      downloadedBytes >= file.length
        ? 100
        : Math.min(99, Math.floor((downloadedBytes / file.length) * 100))

    out.set(key, {
      fileIndex: file.index,
      path: file.path,
      downloadedBytes,
      totalBytes: file.length,
      percent,
      segments,
    })
  }

  return out
}

export function formatFileProgressPercent(progress: FileDownloadProgress): string {
  if (progress.percent >= 100) return '100%'
  if (progress.downloadedBytes > 0 && progress.percent === 0) return '<1%'
  return `${progress.percent}%`
}
