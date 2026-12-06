import { describe, expect, it } from 'vitest';
import { isHtreeDebugEnabled, logHtreeDebug } from '../src/htreeDebug.js';

describe('htreeDebug', () => {
  it('stays disabled and is a no-op outside browser window environments', () => {
    expect(isHtreeDebugEnabled()).toBe(false);
    expect(() => logHtreeDebug('test:event', { ok: true })).not.toThrow();
  });
});
