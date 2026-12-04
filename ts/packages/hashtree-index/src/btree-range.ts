import { LinkType, type CID, type HashTree, type TreeEntry } from '@hashtree/core';

export interface BTreeRangeOptions {
  /**
   * Max concurrent directory node fetches when scanning across multiple leaves.
   * Starts at 1 while locating leaf 0 so narrow/point reads do zero speculative
   * work, then ramps up to `maxParallel` once the consumer moves past leaf 0.
   * Default: 1 (serial traversal).
   */
  maxParallel?: number;
  /** Optional abort signal cancelling directory traversal and speculative prefetches. */
  signal?: AbortSignal;
}

export interface BTreeRangeScanContext {
  tree: HashTree;
  listDirectory?: (node: CID, signal?: AbortSignal) => Promise<TreeEntry[]>;
  entryType: LinkType;
  isLeafNode: (entries: TreeEntry[]) => boolean;
  sortEntries: (entries: TreeEntry[]) => TreeEntry[];
  unescapeKey: (name: string) => string;
  compareKeys: (left: string, right: string) => number;
  rangeFirstEntryIndex: (sorted: TreeEntry[], start: string) => number;
  rangeFirstChildIndex: (sorted: TreeEntry[], start: string) => number;
}

type FrontierNode =
  | {
      kind: 'pending';
      cid: CID;
      inFlight: boolean;
      resolved?: TreeEntry[];
      error?: unknown;
    }
  | {
      kind: 'leaf';
      items: Array<[string, TreeEntry]>;
    };

async function* streamRangeSerial(
  ctx: BTreeRangeScanContext,
  node: CID,
  start: string | undefined,
  end: string | undefined,
  signal: AbortSignal | undefined,
): AsyncGenerator<[string, TreeEntry]> {
  signal?.throwIfAborted();
  const entries = ctx.listDirectory
    ? await ctx.listDirectory(node, signal)
    : await ctx.tree.listDirectory(node, signal);
  signal?.throwIfAborted();
  const sorted = ctx.sortEntries(entries);
  if (ctx.isLeafNode(entries)) {
    const startIndex = start !== undefined ? ctx.rangeFirstEntryIndex(sorted, start) : 0;
    for (let i = startIndex; i < sorted.length; i += 1) {
      const entry = sorted[i]!;
      if (entry.type !== ctx.entryType) {
        continue;
      }
      const key = ctx.unescapeKey(entry.name);
      if (end !== undefined && ctx.compareKeys(key, end) >= 0) {
        return;
      }
      yield [key, entry];
    }
    return;
  }

  const startIndex = start !== undefined ? ctx.rangeFirstChildIndex(sorted, start) : 0;
  for (let i = startIndex; i < sorted.length; i += 1) {
    const child = sorted[i]!;
    if (end !== undefined && ctx.compareKeys(ctx.unescapeKey(child.name), end) >= 0) {
      return;
    }
    yield* streamRangeSerial(ctx, child.cid, start, end, signal);
  }
}

/**
 * Parallel in-order B-tree range scanner. Keeps lookahead at 1 while locating
 * leaf 0 (avoiding wasted reads on narrow/point scans), then pipelines sibling
 * subtree descents in lexicographical order so multi-leaf scans overlap I/O.
 */
async function* streamRangeParallel(
  ctx: BTreeRangeScanContext,
  root: CID,
  start: string | undefined,
  end: string | undefined,
  signal: AbortSignal | undefined,
  maxParallel: number,
): AsyncGenerator<[string, TreeEntry]> {
  const localAbort = new AbortController();
  const frontier: FrontierNode[] = [{ kind: 'pending', cid: root, inFlight: false }];
  let inFlightCount = 0;
  let readyLeaves = 0;
  let leavesConsumed = 0;
  let wakeWaiter: (() => void) | null = null;

  const notify = (): void => {
    const wake = wakeWaiter;
    wakeWaiter = null;
    wake?.();
  };

  const onOuterAbort = () => {
    localAbort.abort(signal?.reason ?? new DOMException('The B-tree range scan was aborted', 'AbortError'));
    notify();
  };
  if (signal?.aborted) {
    onOuterAbort();
  } else {
    signal?.addEventListener('abort', onOuterAbort, { once: true });
  }

  const targetParallel = (): number => {
    if (leavesConsumed === 0) {
      return 1;
    }
    if (leavesConsumed === 1) {
      return Math.min(4, maxParallel);
    }
    if (leavesConsumed === 2) {
      return Math.min(8, maxParallel);
    }
    return maxParallel;
  };

  const expandResolved = (): void => {
    let changed = true;
    while (changed) {
      changed = false;
      for (let i = 0; i < frontier.length; i += 1) {
        const node = frontier[i]!;
        if (node.kind !== 'pending' || !node.resolved) {
          continue;
        }
        const entries = node.resolved;
        const sorted = ctx.sortEntries(entries);
        if (ctx.isLeafNode(entries)) {
          const items: Array<[string, TreeEntry]> = [];
          const startIndex = start !== undefined ? ctx.rangeFirstEntryIndex(sorted, start) : 0;
          for (let j = startIndex; j < sorted.length; j += 1) {
            const entry = sorted[j]!;
            if (entry.type !== ctx.entryType) {
              continue;
            }
            const key = ctx.unescapeKey(entry.name);
            if (end !== undefined && ctx.compareKeys(key, end) >= 0) {
              break;
            }
            items.push([key, entry]);
          }
          if (items.length > 0) {
            frontier[i] = { kind: 'leaf', items };
            readyLeaves += 1;
          } else {
            frontier.splice(i, 1);
            i -= 1;
          }
        } else {
          const startIndex = start !== undefined ? ctx.rangeFirstChildIndex(sorted, start) : 0;
          const children: FrontierNode[] = [];
          for (let j = startIndex; j < sorted.length; j += 1) {
            const child = sorted[j]!;
            if (end !== undefined && ctx.compareKeys(ctx.unescapeKey(child.name), end) >= 0) {
              break;
            }
            children.push({ kind: 'pending', cid: child.cid, inFlight: false });
          }
          frontier.splice(i, 1, ...children);
          i += children.length - 1;
        }
        changed = true;
      }
    }
  };

  const pump = (): void => {
    if (localAbort.signal.aborted) {
      return;
    }
    expandResolved();
    if (frontier.length === 0) {
      return;
    }
    const budget = targetParallel();
    const maxBufferedLeaves = Math.min(6, Math.max(2, Math.ceil(budget / 2)));
    let pendingScanned = 0;
    const maxLookaheadNodes = budget * 2;
    for (let i = 0; i < frontier.length && pendingScanned < maxLookaheadNodes; i += 1) {
      const node = frontier[i]!;
      if (node.kind === 'leaf') {
        continue;
      }
      // Never starve frontier[0] even when later sibling leaves resolved early.
      const isHead = i === 0;
      if (!isHead && (inFlightCount >= budget || readyLeaves >= maxBufferedLeaves)) {
        break;
      }
      pendingScanned += 1;
      if (node.inFlight || node.resolved || node.error !== undefined) {
        continue;
      }
      if (isHead && inFlightCount >= budget && leavesConsumed === 0) {
        break;
      }
      node.inFlight = true;
      inFlightCount += 1;
      const listDir = ctx.listDirectory
        ? ctx.listDirectory(node.cid, localAbort.signal)
        : ctx.tree.listDirectory(node.cid, localAbort.signal);
      void listDir.then(
        (entries) => {
          node.inFlight = false;
          inFlightCount -= 1;
          if (localAbort.signal.aborted) {
            notify();
            return;
          }
          node.resolved = entries;
          pump();
          notify();
        },
        (error) => {
          node.inFlight = false;
          inFlightCount -= 1;
          if (localAbort.signal.aborted) {
            notify();
            return;
          }
          node.error = error;
          notify();
        },
      );
    }
  };

  try {
    while (true) {
      signal?.throwIfAborted();
      pump();
      if (frontier.length === 0) {
        return;
      }
      const head = frontier[0]!;
      if (head.kind === 'leaf') {
        frontier.shift();
        readyLeaves -= 1;
        // Keep leaf 0 narrow so 1-key probes / single-leaf scans trigger zero
        // speculative sibling reads; once past leaf 0, overlap next fetches.
        if (leavesConsumed > 0) {
          leavesConsumed += 1;
          pump();
        }
        for (const item of head.items) {
          signal?.throwIfAborted();
          yield item;
        }
        if (leavesConsumed === 0) {
          leavesConsumed += 1;
        }
        continue;
      }
      if (head.error !== undefined) {
        throw head.error;
      }
      signal?.throwIfAborted();
      await new Promise<void>((resolve) => {
        wakeWaiter = resolve;
      });
    }
  } finally {
    signal?.removeEventListener('abort', onOuterAbort);
    localAbort.abort(new DOMException('The B-tree range scan completed', 'AbortError'));
    frontier.length = 0;
    notify();
  }
}

export async function* streamBTreeRangeEntries(
  ctx: BTreeRangeScanContext,
  root: CID,
  start: string | undefined,
  end: string | undefined,
  options: BTreeRangeOptions = {},
): AsyncGenerator<[string, TreeEntry]> {
  const maxParallel = Math.max(1, Math.trunc(options.maxParallel ?? 1));
  if (maxParallel <= 1) {
    yield* streamRangeSerial(ctx, root, start, end, options.signal);
    return;
  }
  yield* streamRangeParallel(ctx, root, start, end, options.signal, maxParallel);
}
