import type { CID } from '@hashtree/core';
import { BTree } from '@hashtree/index';
import { createdAtFromIndexKey, reverseTimestamp } from './eventKeys.js';
import type { StoredNostrEvent } from './events.js';

const DEFAULT_QUERY_CONCURRENCY = 16;
const RANGE_FILTER_STEP_KEYS = 64;

function compareKeys(left: string, right: string): number {
  if (left === right) return 0;
  const leftLen = left.length;
  const rightLen = right.length;
  for (let i = 0; i < leftLen && i < rightLen; i += 1) {
    const a = left.charCodeAt(i);
    const b = right.charCodeAt(i);
    if (a !== b) {
      if (a < 0xd800 && b < 0xd800) {
        return a < b ? -1 : 1;
      }
      const cpA = left.codePointAt(i)!;
      const cpB = right.codePointAt(i)!;
      return cpA < cpB ? -1 : 1;
    }
  }
  return leftLen < rightLen ? -1 : 1;
}

function incrementPrefix(str: string): string | undefined {
  if (str.length === 0) return undefined;
  const chars = Array.from(str);
  const last = chars.pop()!;
  let nextCodePoint = last.codePointAt(0)! + 1;
  if (nextCodePoint === 0xd800) {
    nextCodePoint = 0xe000;
  }
  if (nextCodePoint > 0x10ffff) {
    return undefined;
  }
  return chars.join('') + String.fromCodePoint(nextCodePoint);
}

export function buildTimeRangeBounds(
  prefix: string,
  since?: number,
  until?: number,
): { start: string | undefined; end: string | undefined } {
  const start = until !== undefined
    ? `${prefix}${reverseTimestamp(until)}:`
    : prefix || undefined;
  const prefixEnd = incrementPrefix(prefix);
  const sinceEnd = since !== undefined ? `${prefix}${reverseTimestamp(since)};` : undefined;
  let end = prefixEnd;
  if (sinceEnd !== undefined && (end === undefined || compareKeys(sinceEnd, end) < 0)) {
    end = sinceEnd;
  }
  return { start, end };
}

export function parseTimeIndexKey(
  key: string,
  isKindTimeAuthor: boolean,
): { createdAt: number; eventId: string; author?: string } {
  if (isKindTimeAuthor) {
    const parts = key.split(':');
    if (parts.length < 4 || !parts[1] || !parts[3]) {
      throw new Error(`Invalid kind-time-author Nostr index key: ${key}`);
    }
    return {
      createdAt: createdAtFromIndexKey(`${parts[1]}:${parts[3]}`),
      author: parts[2],
      eventId: parts[3],
    };
  }
  const lastColon = key.lastIndexOf(':');
  if (lastColon < 0) {
    throw new Error(`Invalid Nostr index key: ${key}`);
  }
  return {
    createdAt: createdAtFromIndexKey(key),
    eventId: key.slice(lastColon + 1),
  };
}

export async function mapConcurrent<T, R>(
  items: readonly T[],
  concurrency: number,
  worker: (item: T, index: number) => Promise<R>,
  signal?: AbortSignal,
): Promise<R[]> {
  if (items.length === 0) return [];
  const results = new Array<R>(items.length);
  let nextIndex = 0;
  const width = Math.min(Math.max(1, Math.trunc(concurrency)), items.length);
  await Promise.all(Array.from({ length: width }, async () => {
    while (nextIndex < items.length) {
      signal?.throwIfAborted();
      const index = nextIndex;
      nextIndex += 1;
      results[index] = await worker(items[index]!, index);
    }
  }));
  return results;
}

type KeyCandidate = {
  iteratorIndex: number;
  createdAt: number;
  eventId: string;
  cid: CID;
};

type RangeStream = {
  iteratorIndex: number;
  iterator: AsyncGenerator<[string, CID]>;
  frontierCreatedAt: number;
  nextMatch: KeyCandidate | null;
  done: boolean;
};

function streamCeiling(stream: RangeStream): number {
  return stream.nextMatch ? stream.nextMatch.createdAt : stream.frontierCreatedAt;
}

export interface RangeMergeOptions {
  btree: BTree;
  indexRoot: CID;
  prefixes: readonly string[];
  isKindTimeAuthor: boolean;
  authors?: readonly string[];
  since?: number;
  until?: number;
  limit?: number;
  concurrency?: number;
  maxParallel?: number;
  signal?: AbortSignal;
  readEvent: (cid: CID) => Promise<StoredNostrEvent | null>;
  matchesQuery: (event: StoredNostrEvent) => boolean;
}

/**
 * Frontier-aware k-way range merge over B-tree time-ordered index prefixes.
 * Probes each prefix with bounded concurrency, advances only the prefix with
 * the newest timestamp frontier (preventing sparse kinds from scanning deep
 * history ahead of dense kinds), and decodes matched event blobs concurrently.
 */
export async function queryTimeOrderedRangePlan(
  options: RangeMergeOptions,
): Promise<StoredNostrEvent[]> {
  const concurrency = Math.max(1, Math.trunc(options.concurrency ?? DEFAULT_QUERY_CONCURRENCY));
  const authorSet = options.isKindTimeAuthor && (options.authors?.length ?? 0) > 0
    ? new Set(options.authors)
    : null;
  const initialFrontier = options.until ?? Number.MAX_SAFE_INTEGER;
  const maxParallelPerStream = options.maxParallel !== undefined
    ? Math.max(1, Math.trunc(options.maxParallel))
    : options.isKindTimeAuthor
      ? Math.min(16, Math.max(4, concurrency))
      : options.prefixes.length === 1
        ? Math.min(6, concurrency)
        : Math.min(4, Math.max(1, Math.floor(concurrency / Math.min(options.prefixes.length, 4))));

  const streams: RangeStream[] = options.prefixes.map((prefix, iteratorIndex) => {
    const { start, end } = buildTimeRangeBounds(prefix, options.since, options.until);
    return {
      iteratorIndex,
      iterator: options.btree.rangeLinks(options.indexRoot, start, end, {
        maxParallel: maxParallelPerStream,
        signal: options.signal,
      })[Symbol.asyncIterator](),
      frontierCreatedAt: initialFrontier,
      nextMatch: null,
      done: false,
    };
  });

  const advanceStream = async (
    stream: RangeStream,
    stopBelowCreatedAt: number,
    maxUnmatched: number,
  ): Promise<void> => {
    let unmatched = 0;
    while (!stream.done && !stream.nextMatch) {
      options.signal?.throwIfAborted();
      const next = await stream.iterator.next();
      if (next.done) {
        stream.done = true;
        stream.frontierCreatedAt = -1;
        return;
      }
      const [key, cid] = next.value;
      const parsed = parseTimeIndexKey(key, options.isKindTimeAuthor);
      if (options.until !== undefined && parsed.createdAt > options.until) {
        continue;
      }
      if (options.since !== undefined && parsed.createdAt < options.since) {
        stream.done = true;
        stream.frontierCreatedAt = -1;
        await stream.iterator.return?.(undefined);
        return;
      }
      stream.frontierCreatedAt = parsed.createdAt;
      if (!authorSet || (parsed.author && authorSet.has(parsed.author))) {
        stream.nextMatch = {
          iteratorIndex: stream.iteratorIndex,
          createdAt: parsed.createdAt,
          eventId: parsed.eventId,
          cid,
        };
        return;
      }
      unmatched += 1;
      if (parsed.createdAt < stopBelowCreatedAt || unmatched >= maxUnmatched) {
        return;
      }
    }
  };

  const pickLeadingStreams = (): { best: RangeStream | null; secondCeiling: number } => {
    let best: RangeStream | null = null;
    let bestCeiling = -Infinity;
    let secondCeiling = -Infinity;
    for (const stream of streams) {
      if (stream.done && !stream.nextMatch) continue;
      const ceiling = streamCeiling(stream);
      const beatsBest = !best || ceiling > bestCeiling || (ceiling === bestCeiling && (
        (Boolean(stream.nextMatch) && !best.nextMatch)
        || (Boolean(stream.nextMatch) && Boolean(best.nextMatch)
          && stream.nextMatch!.eventId < best.nextMatch!.eventId)
      ));
      if (beatsBest) {
        if (best) {
          secondCeiling = Math.max(secondCeiling, bestCeiling);
        }
        best = stream;
        bestCeiling = ceiling;
      } else if (ceiling > secondCeiling) {
        secondCeiling = ceiling;
      }
    }
    return { best, secondCeiling };
  };

  const events: StoredNostrEvent[] = [];
  const seenCandidateIds = new Set<string>();
  const targetLimit = options.limit ?? Number.POSITIVE_INFINITY;

  try {
    await mapConcurrent(
      streams,
      concurrency,
      async (stream) => {
        await advanceStream(stream, Number.NEGATIVE_INFINITY, 1);
      },
      options.signal,
    );

    while (events.length < targetLimit) {
      options.signal?.throwIfAborted();
      const remaining = Number.isFinite(targetLimit) ? targetLimit - events.length : concurrency;
      const batchSize = Math.min(concurrency, Math.max(1, remaining));
      const batch: KeyCandidate[] = [];

      while (batch.length < batchSize) {
        options.signal?.throwIfAborted();
        const { best, secondCeiling } = pickLeadingStreams();
        if (!best) break;
        if (!best.nextMatch) {
          await advanceStream(best, secondCeiling, RANGE_FILTER_STEP_KEYS);
          continue;
        }
        const winner = best.nextMatch;
        best.nextMatch = null;
        if (!seenCandidateIds.has(winner.eventId)) {
          seenCandidateIds.add(winner.eventId);
          batch.push(winner);
        }
        if (batch.length < batchSize) {
          await advanceStream(best, secondCeiling, RANGE_FILTER_STEP_KEYS);
        }
      }
      if (batch.length === 0) break;

      const decoded = await mapConcurrent(
        batch,
        concurrency,
        async (candidate) => await options.readEvent(candidate.cid),
        options.signal,
      );
      for (const event of decoded) {
        if (!event) continue;
        if (options.until !== undefined && event.created_at > options.until) continue;
        if (options.since !== undefined && event.created_at < options.since) continue;
        if (options.matchesQuery(event)) {
          events.push(event);
          if (events.length >= targetLimit) break;
        }
      }
    }
  } finally {
    await Promise.all(streams.map(async (stream) => {
      try {
        await stream.iterator.return?.(undefined);
      } catch {
        // Ignore iterator cleanup errors.
      }
    }));
  }

  return events;
}
