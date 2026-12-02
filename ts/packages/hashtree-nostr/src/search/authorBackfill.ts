import type { CID } from '@hashtree/core';
import type { StoredNostrEvent as RawEvent } from '../events.js';
import type { PostSearchKindCursor } from './postSearchProjection.js';
import type { HashtreeNostrSnapshotReader } from './postSearchSnapshotReader.js';

/** Non-post Nostr protocol noise kinds pruned at the B-tree key level to save disk seeks. */
export const PROTOCOL_NOISE_KINDS: ReadonlySet<number> = new Set([
  0, 3, 5, 6, 7, 16, 9_735, 10_000, 10_002, 30_000,
]);

export const PROTOCOL_AND_KIND1_EXCLUDED: ReadonlySet<number> = new Set([
  1,
  ...PROTOCOL_NOISE_KINDS,
]);

/** Order social graph authors by WoT distance ascending, then pubkey ascending for B-tree locality. */
export function orderedGraphAuthors(
  graphDistances: ReadonlyMap<string, number>,
): Array<{ pubkey: string; distance: number }> {
  return [...graphDistances.entries()]
    .map(([pubkey, distance]) => ({ pubkey, distance }))
    .sort((a, b) => a.distance - b.distance || (a.pubkey < b.pubkey ? -1 : a.pubkey > b.pubkey ? 1 : 0));
}

export function authorCapForDistance(distance: number | undefined): number {
  if (distance === 0) {return Number.MAX_SAFE_INTEGER;}
  if (distance === 1) {return 5_000;}
  if (distance === 2) {return 2_000;}
  if (distance === 3) {return 500;}
  return 150;
}

/** Non-kind-1 sub-cap so tight author quotas keep room reserved for kind-1 notes. */
export function nonKind1CapForDistance(distance: number | undefined): number {
  const cap = authorCapForDistance(distance);
  if (cap === Number.MAX_SAFE_INTEGER) {return cap;}
  return Math.min(cap, Math.max(25, Math.floor(cap * 0.25)));
}

/** Check per-author quota, prioritizing kind-1 notes when an author's budget is tight. */
export function canAdmitAuthorEvent(
  kind: number,
  totalCount: number,
  nonKind1Count: number,
  distance: number | undefined,
): boolean {
  if (totalCount >= authorCapForDistance(distance)) {return false;}
  if (kind !== 1 && nonKind1Count >= nonKind1CapForDistance(distance)) {return false;}
  return true;
}

export interface AuthorBackfillDeps {
  snapshotReader: HashtreeNostrSnapshotReader;
  snapshotRoot: CID;
  pubkey: string;
  distance: number;
  shouldSkipEventId: (id: string) => boolean;
  getAuthorCounts: (pubkey: string) => { total: number; other: number };
  admitEvent: (ev: RawEvent) => Promise<boolean>;
  shouldInterrupt: (addedSoFar: number) => boolean;
}

export interface AuthorBackfillOutcome {
  added: number;
  eventsFound: number;
  hitCap: boolean;
  interrupted: boolean;
}

/**
 * Backfill one author via `by-author-kind-time`:
 *  1) Priority pass for kind-1 notes up to (totalCap - nonKind1Cap)
 *  2) All other non-noise kinds (no kind whitelist) up to nonKind1Cap
 *  3) Fill any unused non-kind-1 budget with additional kind-1 notes up to totalCap
 */
export async function backfillAuthorEvents(deps: AuthorBackfillDeps): Promise<AuthorBackfillOutcome> {
  const { pubkey, distance, snapshotReader, snapshotRoot, shouldSkipEventId, getAuthorCounts, admitEvent } = deps;
  const totalCap = authorCapForDistance(distance);
  const nonKind1Cap = nonKind1CapForDistance(distance);
  const kind1Primary = totalCap === Number.MAX_SAFE_INTEGER
    ? Number.MAX_SAFE_INTEGER
    : Math.max(0, totalCap - nonKind1Cap);
  let counts = getAuthorCounts(pubkey);
  let added = 0;
  let eventsFound = 0;
  let kind1Exhausted = true;
  let phaseACursor: PostSearchKindCursor | null = null;

  if (counts.total < kind1Primary) {
    let scanned = 0;
    for await (const ev of snapshotReader.streamAuthorKind(snapshotRoot, pubkey, 1, { shouldSkipEventId })) {
      eventsFound += 1;
      scanned += 1;
      phaseACursor = { createdAt: ev.created_at, eventId: ev.id };
      if (await admitEvent(ev)) {added += 1; counts = getAuthorCounts(pubkey);}
      if (counts.total >= kind1Primary || scanned >= kind1Primary * 3) {
        kind1Exhausted = false;
        break;
      }
      if (deps.shouldInterrupt(added)) {
        return { added, eventsFound, hitCap: counts.total >= totalCap, interrupted: true };
      }
    }
  }

  if (counts.other < nonKind1Cap && counts.total < totalCap) {
    let scanned = 0;
    const scanCap = nonKind1Cap === Number.MAX_SAFE_INTEGER ? 100_000 : nonKind1Cap * 4;
    for await (const ev of snapshotReader.streamAuthorOtherKinds(snapshotRoot, pubkey, {
      excludeKinds: PROTOCOL_AND_KIND1_EXCLUDED,
      shouldSkipEventId,
    })) {
      eventsFound += 1;
      scanned += 1;
      if (await admitEvent(ev)) {added += 1; counts = getAuthorCounts(pubkey);}
      if (counts.other >= nonKind1Cap || counts.total >= totalCap || scanned >= scanCap) {break;}
      if (deps.shouldInterrupt(added)) {
        return { added, eventsFound, hitCap: counts.total >= totalCap, interrupted: true };
      }
    }
  }

  if (!kind1Exhausted && phaseACursor && counts.total < totalCap) {
    let scanned = 0;
    const scanCap = totalCap === Number.MAX_SAFE_INTEGER ? 100_000 : (totalCap - counts.total) * 3;
    for await (const ev of snapshotReader.streamAuthorKind(snapshotRoot, pubkey, 1, {
      after: phaseACursor,
      shouldSkipEventId,
    })) {
      eventsFound += 1;
      scanned += 1;
      if (await admitEvent(ev)) {added += 1; counts = getAuthorCounts(pubkey);}
      if (counts.total >= totalCap || scanned >= scanCap) {break;}
      if (deps.shouldInterrupt(added)) {
        return { added, eventsFound, hitCap: counts.total >= totalCap, interrupted: true };
      }
    }
  }

  return { added, eventsFound, hitCap: counts.total >= totalCap, interrupted: false };
}
