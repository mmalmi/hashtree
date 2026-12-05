import type { HashtreeNostrQueryOptions } from './types.js';

export class QueryCancellation {
  readonly signal?: AbortSignal;
  readonly deadline?: number;
  private cancelReason: unknown = undefined;
  private cancelled = false;
  private armed = false;
  private disposed = false;
  private timer: ReturnType<typeof setTimeout> | undefined;
  private onSignalAbort: (() => void) | undefined;
  private controller: AbortController | undefined;
  private readonly listeners = new Set<(reason: unknown) => void>();

  constructor(options: HashtreeNostrQueryOptions) {
    this.signal = options.signal;
    this.deadline = normalizeDeadline(options.deadline);
  }

  get isCancelled(): boolean {
    if (this.cancelled) return true;
    if (this.signal?.aborted) {
      this.triggerCancel(abortReason(this.signal));
      return true;
    }
    if (this.deadline !== undefined && Date.now() >= this.deadline) {
      this.triggerCancel(deadlineError());
      return true;
    }
    return false;
  }

  /**
   * AbortSignal reflecting both caller `signal` and `deadline`.
   * Reuses the caller's exact `signal` when no deadline is set.
   */
  get effectiveSignal(): AbortSignal | undefined {
    if (this.deadline === undefined) {
      return this.signal;
    }
    this.ensureArmed();
    if (!this.controller) {
      this.controller = new AbortController();
      if (this.cancelled) {
        this.controller.abort(this.cancelReason);
      }
    }
    return this.controller.signal;
  }

  throwIfCancelled(): void {
    if (this.isCancelled) {
      throw this.cancelReason;
    }
  }

  wait<T>(operation: Promise<T>): Promise<T> {
    if (!this.signal && this.deadline === undefined) {
      return operation;
    }
    if (this.isCancelled) {
      void operation.catch(() => undefined);
      return Promise.reject(this.cancelReason);
    }
    this.ensureArmed();
    if (this.cancelled) {
      void operation.catch(() => undefined);
      return Promise.reject(this.cancelReason);
    }

    return new Promise<T>((resolve, reject) => {
      let settled = false;
      const onCancel = (reason: unknown) => finish(() => reject(reason));
      const finish = (callback: () => void) => {
        if (settled) return;
        settled = true;
        this.listeners.delete(onCancel);
        callback();
      };

      this.listeners.add(onCancel);
      operation.then(
        (value) => finish(() => resolve(value)),
        (error: unknown) => finish(() => reject(error)),
      );
    });
  }

  dispose(): void {
    if (this.disposed) return;
    this.disposed = true;
    if (this.timer !== undefined) {
      clearTimeout(this.timer);
      this.timer = undefined;
    }
    if (this.onSignalAbort) {
      this.signal?.removeEventListener('abort', this.onSignalAbort);
      this.onSignalAbort = undefined;
    }
    this.listeners.clear();
  }

  private ensureArmed(): void {
    if (this.armed || this.cancelled || this.disposed) return;
    this.armed = true;

    if (this.signal) {
      if (this.signal.aborted) {
        this.triggerCancel(abortReason(this.signal));
        return;
      }
      this.onSignalAbort = () => this.triggerCancel(abortReason(this.signal!));
      this.signal.addEventListener('abort', this.onSignalAbort, { once: true });
    }

    if (this.deadline !== undefined) {
      const delay = Math.max(0, this.deadline - Date.now());
      if (delay === 0) {
        this.triggerCancel(deadlineError());
        return;
      }
      this.timer = setTimeout(() => {
        this.timer = undefined;
        this.triggerCancel(deadlineError());
      }, delay);
    }
  }

  private triggerCancel(reason: unknown): void {
    if (this.cancelled) return;
    this.cancelled = true;
    this.cancelReason = reason;
    if (this.timer !== undefined) {
      clearTimeout(this.timer);
      this.timer = undefined;
    }
    if (this.onSignalAbort) {
      this.signal?.removeEventListener('abort', this.onSignalAbort);
      this.onSignalAbort = undefined;
    }
    if (this.controller && !this.controller.signal.aborted) {
      this.controller.abort(reason);
    }
    if (this.listeners.size > 0) {
      const pending = [...this.listeners];
      this.listeners.clear();
      for (const listener of pending) {
        listener(reason);
      }
    }
  }
}

export function isCancellationError(error: unknown): boolean {
  return error instanceof DOMException
    && (error.name === 'AbortError' || error.name === 'TimeoutError');
}

function normalizeDeadline(deadline: number | undefined): number | undefined {
  if (deadline === undefined) return undefined;
  if (!Number.isFinite(deadline) || deadline < 0) {
    throw new TypeError('deadline must be an absolute finite epoch timestamp');
  }
  return deadline;
}

function abortReason(signal: AbortSignal): unknown {
  return signal.reason ?? new DOMException('The query was aborted', 'AbortError');
}

function deadlineError(): DOMException {
  return new DOMException('The query deadline elapsed', 'TimeoutError');
}
