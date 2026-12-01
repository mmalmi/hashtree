/**
 * Tree verification utilities
 */

import { Store, Hash, toHex, hashEquals } from './types.js';
import { tryDecodeTreeNode } from './codec.js';
import { sha256 } from './hash.js';

const MAX_VERIFY_TREE_DEPTH = 128;

/**
 * Verify tree integrity - checks that all referenced hashes exist and match SHA-256
 */
export async function verifyTree(
  store: Store,
  rootHash: Hash
): Promise<{ valid: boolean; missing: Hash[] }> {
  const missing: Hash[] = [];
  const visited = new Set<string>();
  let corrupted = false;

  async function check(hash: Hash, depth: number): Promise<void> {
    if (depth > MAX_VERIFY_TREE_DEPTH) {
      corrupted = true;
      return;
    }
    const hex = toHex(hash);
    if (visited.has(hex)) return;
    visited.add(hex);

    const data = await store.get(hash);
    if (!data) {
      missing.push(hash);
      return;
    }

    const computed = await sha256(data);
    if (!hashEquals(computed, hash)) {
      corrupted = true;
      return;
    }

    const node = tryDecodeTreeNode(data);
    if (node) {
      for (const link of node.links) {
        await check(link.hash, depth + 1);
      }
    }
  }

  await check(rootHash, 0);

  return { valid: missing.length === 0 && !corrupted, missing };
}
