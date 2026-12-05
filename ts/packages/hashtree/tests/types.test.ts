import { describe, it, expect } from 'vitest';
import { toHex, fromHex } from '../src/types.js';

describe('toHex', () => {
  it('should convert empty array', () => {
    expect(toHex(new Uint8Array(0))).toBe('');
  });

  it('should convert bytes to hex', () => {
    expect(toHex(new Uint8Array([0, 255, 16]))).toBe('00ff10');
  });

  it('should pad single digits', () => {
    expect(toHex(new Uint8Array([1, 2, 3]))).toBe('010203');
  });
});

describe('fromHex', () => {
  it('should convert empty string', () => {
    expect(fromHex('')).toEqual(new Uint8Array(0));
  });

  it('should convert hex to bytes', () => {
    expect(fromHex('00ff10')).toEqual(new Uint8Array([0, 255, 16]));
  });

  it('should handle uppercase', () => {
    expect(fromHex('ABCD')).toEqual(new Uint8Array([171, 205]));
  });

  it('should handle mixed case and all 256 byte values', () => {
    const all = Uint8Array.from({ length: 256 }, (_, i) => i);
    const hex = toHex(all);
    expect(fromHex(hex)).toEqual(all);
    expect(fromHex(hex.toUpperCase())).toEqual(all);
  });

  it('should reject odd length and non-hex characters', () => {
    for (const invalid of ['a', 'abc', 'zz', '0g', '/0', ':0', '@0', 'G0', '`0', ' 0', '00\n']) {
      expect(() => fromHex(invalid)).toThrow('Invalid hex string');
    }
  });
});

describe('roundtrip', () => {
  it('should roundtrip correctly', () => {
    const original = new Uint8Array([0, 1, 127, 128, 255]);
    const hex = toHex(original);
    const result = fromHex(hex);
    expect(result).toEqual(original);
  });
});
