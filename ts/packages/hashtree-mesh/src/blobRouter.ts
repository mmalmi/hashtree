import {
  BLOB_MAX_HTL,
  BLOB_NO_RESULT,
  StoreBlobRoute,
  blobData,
  createBlobRequest,
  verifyBlobData,
  type BlobReply,
  type BlobRequest,
  type BlobRoute,
  type BlobRouteContext,
  type Hash,
  type Store,
} from '@hashtree/core';

const OUTCOME_DECAY = 0.88;
const DEFAULT_PRIOR_RTT_MS = 35;
const DEFAULT_PRIOR_MS_PER_MIB = 80;
const UNTRIED_EXPECTED_TIME_MS = 18;
const SIZE_LINEAR_THRESHOLD_MIB = 0.125;
const LARGE_HEDGE_BEATEN_THRESHOLD_MIB = 0.25;
const STALENESS_TIME_HALF_LIFE_S = 12;
const STALENESS_SKIP_GRACE = 4;
const STALENESS_SKIP_HALF_LIFE = 32;
const BYTES_PER_MIB = 1024 * 1024;
const SEARCH_CANCELLED = Symbol('blob-router-cancelled');

export interface BlobRouterConfig {
  id?: string;
  cache?: Store;
  requestTimeoutMs?: number;
  maxRoutes?: number;
  maxRouteAttempts?: number;
  routeAttemptBudget?: number;
  maxInFlight?: number;
  hedgeDelayMs?: number;
  adaptiveHedging?: boolean;
  initialCooldownMs?: number;
  maxCooldownMs?: number;
  explorationInterval?: number;
}

interface NormalizedConfig {
  requestTimeoutMs: number;
  maxRoutes: number;
  maxRouteAttempts: number;
  routeAttemptBudget: number;
  maxInFlight: number;
  hedgeDelayMs: number;
  adaptiveHedging: boolean;
  initialCooldownMs: number;
  maxCooldownMs: number;
  explorationInterval: number;
}

export interface BlobRouterReadOptions {
  htl?: number;
  preferredRouteIds?: readonly string[];
  allowedRouteIds?: readonly string[];
  maxBytes?: number;
  expectedBytes?: number;
  onChunk?: (bytes: number) => void;
  context?: BlobRouteContext;
}

export interface BlobRouterResult {
  data: Uint8Array;
  routeId: string;
}

export interface BlobRouteOutcomeSnapshot {
  successfulWeight: number;
  missWeight: number;
  failureWeight: number;
  timeoutWeight: number;
  successfulLatencyMs?: number;
  missLatencyMs?: number;
  msPerMib?: number;
  expectedTimeMs: number;
  coolingDown: boolean;
}

interface RouteOutcome {
  successes: number;
  misses: number;
  failures: number;
  timeouts: number;
  observations: number;
  successfulLatencyMs?: number;
  rttVarMs: number;
  msPerMib?: number;
  missLatencyMs?: number;
  consecutiveFailures: number;
  consecutiveHedgeLosses: number;
  cooldownUntilMs?: number;
  lastAttemptMs?: number;
  lastSearch: number;
}

type AttemptOutcome =
  | { type: 'data'; route: BlobRoute; data: Uint8Array; elapsedMs: number }
  | { type: 'no-result'; route: BlobRoute; elapsedMs: number }
  | { type: 'failure'; route: BlobRoute; error: Error; elapsedMs: number };

interface Attempt {
  route: BlobRoute;
  controller: AbortController;
  startedMs: number;
  hedgeDelayMs: number;
  promise: Promise<AttemptOutcome>;
}

const DEFAULT_CONFIG: NormalizedConfig = {
  requestTimeoutMs: 10_000,
  maxRoutes: 32,
  maxRouteAttempts: 32,
  routeAttemptBudget: 4,
  maxInFlight: 2,
  hedgeDelayMs: 75,
  adaptiveHedging: true,
  initialCooldownMs: 250,
  maxCooldownMs: 10_000,
  explorationInterval: 0,
};

function asError(error: unknown): Error {
  return error instanceof Error ? error : new Error(String(error));
}

function finiteInteger(name: string, value: number, minimum: number): number {
  if (!Number.isSafeInteger(value) || value < minimum) {
    throw new RangeError(`${name} must be an integer of at least ${minimum}`);
  }
  return value;
}

function finiteDuration(name: string, value: number, minimum: number): number {
  if (!Number.isFinite(value) || value < minimum) {
    throw new RangeError(`${name} must be at least ${minimum}ms`);
  }
  return value;
}

function routeTier(route: BlobRoute): number {
  return route.tier ?? 0;
}

function normalizeConfig(config: BlobRouterConfig): NormalizedConfig {
  return {
    requestTimeoutMs: finiteDuration(
      'requestTimeoutMs',
      config.requestTimeoutMs ?? DEFAULT_CONFIG.requestTimeoutMs,
      1,
    ),
    maxRoutes: finiteInteger('maxRoutes', config.maxRoutes ?? DEFAULT_CONFIG.maxRoutes, 1),
    maxRouteAttempts: finiteInteger(
      'maxRouteAttempts',
      config.maxRouteAttempts ?? DEFAULT_CONFIG.maxRouteAttempts,
      1,
    ),
    routeAttemptBudget: finiteInteger(
      'routeAttemptBudget',
      config.routeAttemptBudget ?? DEFAULT_CONFIG.routeAttemptBudget,
      1,
    ),
    maxInFlight: finiteInteger(
      'maxInFlight',
      config.maxInFlight ?? DEFAULT_CONFIG.maxInFlight,
      1,
    ),
    hedgeDelayMs: finiteDuration(
      'hedgeDelayMs',
      config.hedgeDelayMs ?? DEFAULT_CONFIG.hedgeDelayMs,
      0,
    ),
    adaptiveHedging: config.adaptiveHedging ?? DEFAULT_CONFIG.adaptiveHedging,
    initialCooldownMs: finiteDuration(
      'initialCooldownMs',
      config.initialCooldownMs ?? DEFAULT_CONFIG.initialCooldownMs,
      0,
    ),
    maxCooldownMs: finiteDuration(
      'maxCooldownMs',
      config.maxCooldownMs ?? DEFAULT_CONFIG.maxCooldownMs,
      0,
    ),
    explorationInterval: finiteInteger(
      'explorationInterval',
      config.explorationInterval ?? DEFAULT_CONFIG.explorationInterval,
      0,
    ),
  };
}

function validateRoutes(routes: readonly BlobRoute[], maxRoutes: number): void {
  if (routes.length > maxRoutes) {
    throw new Error(`Blob router has ${routes.length} routes, exceeding its bound of ${maxRoutes}`);
  }
  const ids = new Set<string>();
  for (const route of routes) {
    if (!route.id) throw new Error('Blob route identity must not be empty');
    if (route.tier !== undefined && (!Number.isSafeInteger(route.tier) || route.tier < 0)) {
      throw new RangeError(`Blob route ${route.id} tier must be a non-negative integer`);
    }
    if (ids.has(route.id)) throw new Error(`Duplicate blob route identity ${route.id}`);
    ids.add(route.id);
  }
}

function defaultOutcome(): RouteOutcome {
  return {
    successes: 0,
    misses: 0,
    failures: 0,
    timeouts: 0,
    observations: 0,
    rttVarMs: 25,
    consecutiveFailures: 0,
    consecutiveHedgeLosses: 0,
    lastSearch: 0,
  };
}

function decay(outcome: RouteOutcome): void {
  outcome.successes *= OUTCOME_DECAY;
  outcome.misses *= OUTCOME_DECAY;
  outcome.failures *= OUTCOME_DECAY;
  outcome.timeouts *= OUTCOME_DECAY;
}

function predictHitMs(outcome: RouteOutcome, expectedBytes?: number): number {
  const base = outcome.successfulLatencyMs ?? DEFAULT_PRIOR_RTT_MS;
  const mb = expectedBytes !== undefined && expectedBytes > 0 ? expectedBytes / BYTES_PER_MIB : 0;
  if (mb <= SIZE_LINEAR_THRESHOLD_MIB) {
    return base;
  }
  return base + (outcome.msPerMib ?? DEFAULT_PRIOR_MS_PER_MIB) * mb;
}

/**
 * Expected Time-to-Blob (Smith index + size-linear RTT/bandwidth + untried optimism + staleness decay).
 * Lower values are preferred.
 */
function expectedTimeMs(
  outcome: RouteOutcome,
  expectedBytes: number | undefined,
  now: number,
  searches: number,
  tierRouteCount: number,
): number {
  if (outcome.observations === 0) {
    return UNTRIED_EXPECTED_TIME_MS;
  }

  const idleSec = outcome.lastAttemptMs !== undefined
    ? Math.max(0, (now - outcome.lastAttemptMs) / 1_000)
    : 0;
  const skipped = Math.max(0, searches - outcome.lastSearch);
  const sdTime = idleSec > 1 ? 0.5 ** (idleSec / STALENESS_TIME_HALF_LIFE_S) : 1;
  const sdSkip = skipped > STALENESS_SKIP_GRACE
    ? 0.5 ** ((skipped - STALENESS_SKIP_GRACE) / STALENESS_SKIP_HALF_LIFE)
    : 1;
  const sd = Math.min(sdTime, sdSkip);

  const h = outcome.successes * sd;
  const m = outcome.misses * sd;
  const err = outcome.failures * sd;
  const to = outcome.timeouts * sd;
  const n = h + m + err + to;

  const meanP = (h + 1.1) / (n + 2.0);
  const ucb = Math.sqrt(Math.log(searches + 2) / (n + 2.0)) * 0.14;
  const pHit = Math.min(0.99, Math.max(0.02, meanP + ucb));

  const hitMs = predictHitMs(outcome, expectedBytes);
  const rawMissMs = outcome.missLatencyMs ?? Math.min(90, hitMs);
  const effMissMs = tierRouteCount > 1
    ? Math.min(rawMissMs, Math.max(120, hitMs * 2.5))
    : rawMissMs;
  const hardErrRate = err / (n + 1.5);
  const timeoutRate = to / (n + 1.5);

  return hitMs
    + ((1 - pHit) / pHit) * effMissMs
    + hardErrRate * 110
    + timeoutRate * 25;
}

function sleepNull(ms: number): { promise: Promise<null>; cancel: () => void } {
  let timeout: ReturnType<typeof setTimeout> | undefined;
  return {
    promise: new Promise((resolve) => {
      timeout = setTimeout(() => resolve(null), ms);
    }),
    cancel: () => {
      if (timeout !== undefined) clearTimeout(timeout);
    },
  };
}

function isRouteBackedByStore(route: BlobRoute, store: Store): boolean {
  if (route instanceof StoreBlobRoute) {
    return route.usesStore(store);
  }
  const maybeUsesStore = (route as { usesStore?: unknown }).usesStore;
  return typeof maybeUsesStore === 'function'
    && (maybeUsesStore as (candidate: Store) => boolean).call(route, store);
}

/** Adaptive read routing across opaque local or network blob targets. */
export class BlobRouter implements BlobRoute {
  readonly id: string;
  private routes: BlobRoute[];
  private readonly cache?: Store;
  private readonly config: NormalizedConfig;
  private readonly routeOutcomes = new Map<string, RouteOutcome>();
  private searches = 0;

  constructor(routes: readonly BlobRoute[], config: BlobRouterConfig = {}) {
    this.id = config.id ?? 'blob-router';
    if (!this.id) throw new Error('Blob router identity must not be empty');
    this.config = normalizeConfig(config);
    this.cache = config.cache;
    validateRoutes(routes, this.config.maxRoutes);
    this.routes = [...routes];
    for (const route of routes) this.routeOutcomes.set(route.id, defaultOutcome());
  }

  setRoutes(routes: readonly BlobRoute[]): void {
    validateRoutes(routes, this.config.maxRoutes);
    const previous = new Map<string, BlobRoute>();
    for (const route of this.routes) {
      previous.set(route.id, route);
    }
    const nextById = new Map<string, BlobRoute>();
    for (const route of routes) {
      nextById.set(route.id, route);
    }
    for (const [id] of this.routeOutcomes) {
      const replacement = nextById.get(id);
      if (!replacement || previous.get(id) !== replacement) {
        this.routeOutcomes.delete(id);
      }
    }
    for (const route of routes) {
      if (!this.routeOutcomes.has(route.id)) {
        this.routeOutcomes.set(route.id, defaultOutcome());
      }
    }
    this.routes = [...routes];
  }

  routeCount(): number {
    return this.routes.length;
  }

  outcomes(expectedBytes?: number): Record<string, BlobRouteOutcomeSnapshot> {
    const now = Date.now();
    const tierCounts = new Map<number, number>();
    for (const route of this.routes) {
      const t = routeTier(route);
      tierCounts.set(t, (tierCounts.get(t) ?? 0) + 1);
    }
    const tierByRoute = new Map<string, number>();
    for (const route of this.routes) {
      tierByRoute.set(route.id, routeTier(route));
    }
    return Object.fromEntries([...this.routeOutcomes].map(([id, outcome]) => {
      const t = tierByRoute.get(id) ?? 0;
      const tierCount = tierCounts.get(t) ?? this.routeOutcomes.size;
      return [id, {
        successfulWeight: outcome.successes,
        missWeight: outcome.misses,
        failureWeight: outcome.failures,
        timeoutWeight: outcome.timeouts,
        successfulLatencyMs: outcome.successfulLatencyMs,
        missLatencyMs: outcome.missLatencyMs,
        msPerMib: outcome.msPerMib,
        expectedTimeMs: expectedTimeMs(outcome, expectedBytes, now, this.searches, tierCount),
        coolingDown: (outcome.cooldownUntilMs ?? 0) > now,
      }];
    }));
  }

  async get(hash: Hash, preferredRouteIds?: readonly string[]): Promise<Uint8Array | null> {
    return (await this.getDetailed(hash, { preferredRouteIds }))?.data ?? null;
  }

  getDetailed(hash: Hash, options: BlobRouterReadOptions = {}): Promise<BlobRouterResult | null> {
    return this.getRequest(createBlobRequest(hash, options.htl), options);
  }

  async read(request: BlobRequest, context?: BlobRouteContext): Promise<BlobReply> {
    const result = await this.getRequest(request, { context });
    return result ? blobData(result.data) : BLOB_NO_RESULT;
  }

  async getRequest(
    request: BlobRequest,
    options: BlobRouterReadOptions = {},
  ): Promise<BlobRouterResult | null> {
    if (!Number.isSafeInteger(request.htl) || request.htl < 0 || request.htl > BLOB_MAX_HTL) {
      throw new RangeError(`Blob request HTL must be an integer from 0 to ${BLOB_MAX_HTL}`);
    }
    const maxBytes = options.maxBytes ?? options.context?.maxBytes;
    if (maxBytes !== undefined && (!Number.isSafeInteger(maxBytes) || maxBytes < 0)) {
      throw new RangeError('Blob maxBytes must be a non-negative integer');
    }
    const expectedBytes = options.expectedBytes ?? options.context?.expectedBytes;
    if (expectedBytes !== undefined && (!Number.isFinite(expectedBytes) || expectedBytes < 0)) {
      throw new RangeError('Blob expectedBytes must be a non-negative number');
    }
    const outerOnChunk = options.onChunk ?? options.context?.onChunk;

    const outerSignal = options.context?.signal;
    if (outerSignal?.aborted) {
      throw new Error('Blob retrieval was cancelled before the search started');
    }
    const now = Date.now();
    const ownDeadline = now + this.config.requestTimeoutMs;
    const deadlineMs = Math.min(options.context?.deadlineMs ?? ownDeadline, ownDeadline);
    if (deadlineMs <= now) throw new Error('Blob retrieval deadline expired before the search started');

    const outerBudget = options.context?.attemptBudget ?? this.config.maxRouteAttempts;
    const maxAttempts = Math.min(this.config.maxRouteAttempts, outerBudget);
    if (maxAttempts < 1) throw new Error('Blob retrieval has no route attempt budget');

    const ordered = this.orderedRoutes(
      options.preferredRouteIds,
      options.allowedRouteIds,
      expectedBytes,
      now,
    );
    if (ordered.length === 0) return null;
    const attemptLimit = Math.min(maxAttempts, ordered.length);
    const maxInFlight = Math.min(this.config.maxInFlight, attemptLimit);
    const attempts = new Map<string, Attempt>();
    const failures: Error[] = [];
    let nextRoute = 0;
    let attempted = 0;
    let activeTier: number | undefined;
    let reportedBytes = 0;
    let cancelSearch: (() => void) | undefined;
    const cancellation = outerSignal
      ? new Promise<typeof SEARCH_CANCELLED>((resolve) => {
        cancelSearch = () => resolve(SEARCH_CANCELLED);
        outerSignal.addEventListener('abort', cancelSearch, { once: true });
      })
      : undefined;
    const clearCancellation = (): void => {
      if (cancelSearch) outerSignal?.removeEventListener('abort', cancelSearch);
    };
    const routeAttemptBudget = Math.max(1, Math.min(this.config.routeAttemptBudget, outerBudget));

    const mayLaunch = (): boolean => {
      if (attempted >= attemptLimit || nextRoute >= ordered.length) {
        return false;
      }
      if (attempts.size === 0) {
        return true;
      }
      if (attempts.size >= maxInFlight) {
        return false;
      }
      return routeTier(ordered[nextRoute]!) === activeTier;
    };

    const launch = (): number => {
      const route = ordered[nextRoute++]!;
      attempted += 1;
      activeTier = routeTier(route);
      const controller = new AbortController();
      const abort = outerSignal ? (): void => controller.abort(outerSignal.reason) : undefined;
      if (abort) outerSignal?.addEventListener('abort', abort, { once: true });
      let attemptBytes = 0;
      const attemptOnChunk = outerOnChunk
        ? (delta: number): void => {
          if (delta <= 0) return;
          attemptBytes += delta;
          if (attemptBytes > reportedBytes) {
            const advance = attemptBytes - reportedBytes;
            reportedBytes = attemptBytes;
            outerOnChunk(advance);
          }
        }
        : undefined;
      const routeContext: BlobRouteContext = {
        signal: controller.signal,
        deadlineMs,
        attemptBudget: routeAttemptBudget,
        ...(maxBytes !== undefined ? { maxBytes } : {}),
        ...(expectedBytes !== undefined ? { expectedBytes } : {}),
        ...(attemptOnChunk ? { onChunk: attemptOnChunk } : {}),
      };
      const started = Date.now();
      const hedgeDelayMs = this.computeHedgeDelayMs(route.id, expectedBytes);
      let readPromise: Promise<BlobReply>;
      try {
        readPromise = route.read(request, routeContext);
      } catch (error) {
        if (abort) outerSignal?.removeEventListener('abort', abort);
        attempts.set(route.id, {
          route,
          controller,
          startedMs: started,
          hedgeDelayMs,
          promise: Promise.resolve<AttemptOutcome>({
            type: 'failure',
            route,
            error: asError(error),
            elapsedMs: Math.max(1, Date.now() - started),
          }),
        });
        return hedgeDelayMs;
      }
      const promise = readPromise
        .then((reply): AttemptOutcome => reply.type === 'data'
          ? { type: 'data', route, data: reply.data, elapsedMs: Math.max(1, Date.now() - started) }
          : { type: 'no-result', route, elapsedMs: Math.max(1, Date.now() - started) })
        .catch((error: unknown): AttemptOutcome => ({
          type: 'failure',
          route,
          error: asError(error),
          elapsedMs: Math.max(1, Date.now() - started),
        }))
        .finally(() => {
          if (abort) outerSignal?.removeEventListener('abort', abort);
        });
      attempts.set(route.id, { route, controller, startedMs: started, hedgeDelayMs, promise });
      return hedgeDelayMs;
    };

    const abortPending = (): void => {
      for (const attempt of attempts.values()) attempt.controller.abort();
    };

    let nextHedgeMs = Date.now() + launch();

    while (attempts.size > 0) {
      const canHedge = mayLaunch();
      const waitUntilMs = canHedge ? Math.min(nextHedgeMs, deadlineMs) : deadlineMs;
      const timer = sleepNull(Math.max(0, waitUntilMs - Date.now()));
      const racers: Array<Promise<AttemptOutcome | null | typeof SEARCH_CANCELLED>> = [];
      for (const attempt of attempts.values()) {
        racers.push(attempt.promise);
      }
      racers.push(timer.promise);
      if (cancellation) racers.push(cancellation);
      const winner = await Promise.race(racers);
      timer.cancel();

      if (winner === SEARCH_CANCELLED) {
        abortPending();
        clearCancellation();
        throw new Error('Blob retrieval was cancelled');
      }
      if (winner === null) {
        const currentNow = Date.now();
        if (currentNow >= deadlineMs) {
          for (const attempt of attempts.values()) {
            this.recordTimeout(attempt.route.id, Math.max(1, currentNow - attempt.startedMs));
          }
          abortPending();
          clearCancellation();
          throw new Error('Blob retrieval timed out before the search completed');
        }
        if (mayLaunch()) {
          nextHedgeMs = Date.now() + launch();
        }
        continue;
      }

      const winnerAttempt = attempts.get(winner.route.id);
      attempts.delete(winner.route.id);
      if (attempts.size === 0) {
        activeTier = undefined;
      }
      if (winner.type === 'data') {
        try {
          const data = await verifyBlobData(request.hash, winner.data, winner.route.id, undefined, maxBytes);
          const settledAt = Date.now();
          const observedBytes = Math.max(expectedBytes ?? 0, data.byteLength);
          this.recordSuccess(winner.route.id, winner.elapsedMs, data.byteLength);
          if (this.config.hedgeDelayMs > 0 && winnerAttempt) {
            // Pending routes launched before the winning hedged sibling that
            // stalled past their hedge threshold record bandwidth/timeout feedback
            // so slow or hanging routes do not repeatedly stall subsequent reads.
            for (const other of attempts.values()) {
              const elapsed = settledAt - other.startedMs;
              if (
                other.startedMs <= winnerAttempt.startedMs
                && elapsed >= other.hedgeDelayMs
              ) {
                this.recordHedgeBeaten(other.route.id, elapsed, observedBytes, settledAt);
              }
            }
          }
          abortPending();
          clearCancellation();
          if (outerOnChunk && data.byteLength > reportedBytes) {
            outerOnChunk(data.byteLength - reportedBytes);
            reportedBytes = data.byteLength;
          }
          if (this.cache && !isRouteBackedByStore(winner.route, this.cache)) {
            void this.cache.put(request.hash, data).catch(() => false);
          }
          return { data, routeId: winner.route.id };
        } catch (error) {
          this.recordFailure(winner.route.id, winner.elapsedMs);
          failures.push(asError(error));
        }
      } else if (winner.type === 'no-result') {
        this.recordNoResult(winner.route.id, winner.elapsedMs);
      } else {
        this.recordFailure(winner.route.id, winner.elapsedMs);
        failures.push(new Error(`Blob route ${winner.route.id}: ${winner.error.message}`));
      }

      if (mayLaunch()) {
        nextHedgeMs = Date.now() + launch();
      }
    }

    if (attempted < ordered.length) {
      clearCancellation();
      throw new Error(
        `Blob retrieval exhausted its bounded route attempt budget (${attempted}/${ordered.length})`,
      );
    }
    if (failures.length > 0) {
      clearCancellation();
      throw new AggregateError(failures, `Blob retrieval was incomplete: ${failures[0]!.message}`);
    }
    clearCancellation();
    return null;
  }

  private computeHedgeDelayMs(routeId: string, expectedBytes?: number): number {
    if (this.config.hedgeDelayMs === 0) {
      return 0;
    }
    if (!this.config.adaptiveHedging) {
      return this.config.hedgeDelayMs;
    }
    const outcome = this.outcome(routeId);
    if (outcome.successfulLatencyMs === undefined) {
      return this.config.hedgeDelayMs;
    }
    const pred = predictHitMs(outcome, expectedBytes);
    const n = outcome.successes + outcome.misses + outcome.failures + outcome.timeouts;
    const pHit = (outcome.successes + 1) / (n + 2);
    const tailGuard = pred + 1.6 * outcome.rttVarMs;
    const raw = pHit >= 0.80
      ? tailGuard
      : Math.min(tailGuard, Math.max(20, pred * 1.1));
    const mb = expectedBytes !== undefined && expectedBytes > 0 ? expectedBytes / BYTES_PER_MIB : 0;
    const minHedge = Math.min(15, this.config.hedgeDelayMs);
    const maxHedge = mb > LARGE_HEDGE_BEATEN_THRESHOLD_MIB
      ? Math.min(1_500, Math.max(400, pred * 1.35))
      : Math.max(400, this.config.hedgeDelayMs);
    return Math.round(Math.max(minHedge, Math.min(maxHedge, raw)));
  }

  private orderedRoutes(
    preferredRouteIds?: readonly string[],
    allowedRouteIds?: readonly string[],
    expectedBytes?: number,
    now = Date.now(),
  ): BlobRoute[] {
    const allowed = allowedRouteIds ? new Set(allowedRouteIds) : null;
    const routes: Array<{ route: BlobRoute; orderIndex: number }> = [];
    for (let i = 0; i < this.routes.length; i += 1) {
      const route = this.routes[i]!;
      if (allowed && !allowed.has(route.id) && !(route.groupId && allowed.has(route.groupId))) {
        continue;
      }
      if (route.isAvailable && !route.isAvailable()) {
        continue;
      }
      routes.push({ route, orderIndex: i });
    }

    this.searches = (this.searches + 1) % Number.MAX_SAFE_INTEGER;
    if (routes.length <= 1) {
      return routes.map((entry) => entry.route);
    }

    let preferred: Map<string, number> | null = null;
    if (preferredRouteIds && preferredRouteIds.length > 0) {
      preferred = new Map<string, number>();
      for (let i = 0; i < preferredRouteIds.length; i += 1) {
        preferred.set(preferredRouteIds[i]!, i);
      }
    }

    const tierCounts = new Map<number, number>();
    for (const { route } of routes) {
      const tier = routeTier(route);
      tierCounts.set(tier, (tierCounts.get(tier) ?? 0) + 1);
    }

    const scored = routes.map(({ route, orderIndex }) => {
      const outcome = this.outcome(route.id);
      const tier = routeTier(route);
      const preferredRank = preferred
        ? (preferred.get(route.id) ?? (route.groupId ? preferred.get(route.groupId) : undefined))
        : undefined;
      return {
        route,
        tier,
        orderIndex,
        preferredRank,
        coolingDown: (outcome.cooldownUntilMs ?? 0) > now ? 1 : 0,
        expectedMs: expectedTimeMs(
          outcome,
          expectedBytes,
          now,
          this.searches,
          tierCounts.get(tier) ?? 1,
        ),
        lastSearch: outcome.lastSearch,
        lastAttemptMs: outcome.lastAttemptMs ?? 0,
      };
    });

    scored.sort((left, right) => {
      if (left.tier !== right.tier) {
        return left.tier - right.tier;
      }
      if (left.preferredRank !== undefined || right.preferredRank !== undefined) {
        if (left.preferredRank === undefined) return 1;
        if (right.preferredRank === undefined) return -1;
        if (left.preferredRank !== right.preferredRank) return left.preferredRank - right.preferredRank;
      }
      const cooldownDiff = left.coolingDown - right.coolingDown;
      if (cooldownDiff !== 0) return cooldownDiff;
      const expectedDiff = left.expectedMs - right.expectedMs;
      if (Math.abs(expectedDiff) > 1e-6) return expectedDiff;
      const searchDiff = left.lastSearch - right.lastSearch;
      if (searchDiff !== 0) return searchDiff;
      const attemptDiff = left.lastAttemptMs - right.lastAttemptMs;
      if (attemptDiff !== 0) return attemptDiff;
      return left.orderIndex - right.orderIndex;
    });

    const explore = this.config.explorationInterval > 0
      && this.searches % this.config.explorationInterval === 0;
    if (explore) {
      let tierStart = 0;
      while (tierStart < scored.length) {
        const tier = scored[tierStart]!.tier;
        let tierEnd = tierStart + 1;
        while (tierEnd < scored.length && scored[tierEnd]!.tier === tier) {
          tierEnd += 1;
        }
        let candidateStart = tierStart;
        while (candidateStart < tierEnd && scored[candidateStart]!.preferredRank !== undefined) {
          candidateStart += 1;
        }
        let probeIdx = -1;
        for (let i = candidateStart; i < tierEnd; i += 1) {
          const candidate = scored[i]!;
          if (candidate.coolingDown) continue;
          if (probeIdx === -1) {
            probeIdx = i;
          } else {
            const best = scored[probeIdx]!;
            if (
              candidate.lastSearch < best.lastSearch
              || (candidate.lastSearch === best.lastSearch && (
                candidate.lastAttemptMs < best.lastAttemptMs
                || (candidate.lastAttemptMs === best.lastAttemptMs
                  && candidate.orderIndex < best.orderIndex)
              ))
            ) {
              probeIdx = i;
            }
          }
        }
        if (probeIdx > candidateStart) {
          const [probe] = scored.splice(probeIdx, 1);
          scored.splice(candidateStart, 0, probe!);
        }
        tierStart = tierEnd;
      }
    }

    return scored.map((entry) => entry.route);
  }

  private outcome(routeId: string): RouteOutcome {
    let outcome = this.routeOutcomes.get(routeId);
    if (!outcome) {
      outcome = defaultOutcome();
      this.routeOutcomes.set(routeId, outcome);
    }
    return outcome;
  }

  private recordSuccess(routeId: string, elapsedMs: number, byteLength: number): void {
    const outcome = this.outcome(routeId);
    decay(outcome);
    outcome.successes += 1;
    outcome.observations += 1;
    const mb = byteLength / BYTES_PER_MIB;
    if (mb > SIZE_LINEAR_THRESHOLD_MIB) {
      const baseRtt = outcome.successfulLatencyMs ?? Math.min(elapsedMs * 0.3, 60);
      const obsSlope = Math.max(0, (elapsedMs - baseRtt) / mb);
      outcome.msPerMib = outcome.msPerMib === undefined
        ? obsSlope
        : 0.75 * outcome.msPerMib + 0.25 * obsSlope;
      if (outcome.successfulLatencyMs === undefined) {
        outcome.successfulLatencyMs = baseRtt;
        outcome.rttVarMs = baseRtt * 0.3;
      }
    } else if (outcome.successfulLatencyMs === undefined) {
      outcome.successfulLatencyMs = elapsedMs;
      outcome.rttVarMs = elapsedMs * 0.3;
    } else {
      const diff = Math.abs(elapsedMs - outcome.successfulLatencyMs);
      const clampedDiff = Math.min(diff, Math.max(25, outcome.successfulLatencyMs * 1.2));
      outcome.rttVarMs = 0.75 * outcome.rttVarMs + 0.25 * clampedDiff;
      outcome.successfulLatencyMs = 0.85 * outcome.successfulLatencyMs
        + 0.15 * Math.min(elapsedMs, outcome.successfulLatencyMs * 3 + 50);
    }
    outcome.consecutiveFailures = 0;
    outcome.consecutiveHedgeLosses = 0;
    outcome.cooldownUntilMs = undefined;
    outcome.lastAttemptMs = Date.now();
    outcome.lastSearch = this.searches;
  }

  private recordNoResult(routeId: string, elapsedMs: number): void {
    const outcome = this.outcome(routeId);
    decay(outcome);
    outcome.misses += 1;
    outcome.observations += 1;
    outcome.missLatencyMs = outcome.missLatencyMs === undefined
      ? elapsedMs
      : 0.8 * outcome.missLatencyMs + 0.2 * elapsedMs;
    outcome.consecutiveFailures = 0;
    outcome.consecutiveHedgeLosses = 0;
    outcome.cooldownUntilMs = undefined;
    outcome.lastAttemptMs = Date.now();
    outcome.lastSearch = this.searches;
  }

  private recordFailure(routeId: string, elapsedMs: number): void {
    const outcome = this.outcome(routeId);
    decay(outcome);
    outcome.failures += 1;
    outcome.observations += 1;
    outcome.missLatencyMs = outcome.missLatencyMs === undefined
      ? elapsedMs
      : 0.8 * outcome.missLatencyMs + 0.2 * elapsedMs;
    this.applyCooldown(outcome, Date.now());
  }

  private recordTimeout(routeId: string, elapsedMs: number): void {
    const outcome = this.outcome(routeId);
    decay(outcome);
    outcome.timeouts += 1;
    outcome.observations += 1;
    const boundedMs = Math.max(elapsedMs, 250);
    outcome.missLatencyMs = outcome.missLatencyMs === undefined
      ? boundedMs
      : 0.8 * outcome.missLatencyMs + 0.2 * boundedMs;
    this.applyCooldown(outcome, Date.now());
  }

  private recordHedgeBeaten(
    routeId: string,
    elapsedMs: number,
    observedBytes: number,
    now: number,
  ): void {
    const outcome = this.outcome(routeId);
    outcome.observations += 1;
    const mb = observedBytes / BYTES_PER_MIB;
    if (
      mb > LARGE_HEDGE_BEATEN_THRESHOLD_MIB
      && outcome.successfulLatencyMs !== undefined
      && outcome.successes > 0.5
    ) {
      const lowerSlope = Math.max(outcome.msPerMib ?? 0, (elapsedMs * 3.0) / mb);
      outcome.msPerMib = outcome.msPerMib === undefined
        ? lowerSlope
        : 0.4 * outcome.msPerMib + 0.6 * lowerSlope;
      outcome.lastAttemptMs = now;
      outcome.lastSearch = this.searches;
      return;
    }
    decay(outcome);
    outcome.timeouts += 1;
    const missSample = outcome.missLatencyMs === undefined
      ? Math.max(elapsedMs * 2, 150)
      : Math.max(elapsedMs, 80);
    outcome.missLatencyMs = outcome.missLatencyMs === undefined
      ? missSample
      : 0.8 * outcome.missLatencyMs + 0.2 * missSample;
    outcome.consecutiveHedgeLosses += 1;
    if (outcome.successfulLatencyMs === undefined || outcome.consecutiveHedgeLosses >= 2) {
      this.applyCooldown(outcome, now);
    } else {
      outcome.lastAttemptMs = now;
      outcome.lastSearch = this.searches;
    }
  }

  private applyCooldown(outcome: RouteOutcome, now: number): void {
    outcome.consecutiveFailures += 1;
    const multiplier = 2 ** Math.min(16, outcome.consecutiveFailures - 1);
    const cooldownMs = Math.min(
      this.config.maxCooldownMs,
      this.config.initialCooldownMs * multiplier,
    );
    outcome.lastAttemptMs = now;
    outcome.lastSearch = this.searches;
    outcome.cooldownUntilMs = now + cooldownMs;
  }
}
