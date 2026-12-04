import { HashTree, LinkType, toHex } from '@hashtree/core';
import { streamBTreeRangeEntries } from './btree-range.js';
const textEncoder = new TextEncoder();
const textDecoder = new TextDecoder();
const DEFAULT_NODE_CACHE_SIZE = 512;
export class BTree {
    tree;
    order;
    maxKeys;
    nodeCacheSize;
    nodeCache = new Map();
    inFlightDirs = new Map();
    constructor(store, options = {}) {
        this.tree = new HashTree({ store });
        this.order = options.order ?? 32;
        this.maxKeys = this.order - 1;
        this.nodeCacheSize = options.nodeCacheSize === undefined
            ? DEFAULT_NODE_CACHE_SIZE
            : Math.max(0, Math.trunc(options.nodeCacheSize));
    }
    async listDirectoryCached(node, signal) {
        signal?.throwIfAborted();
        if (this.nodeCacheSize === 0) {
            return this.tree.listDirectory(node, signal);
        }
        const key = cidCacheKey(node);
        const cached = this.nodeCache.get(key);
        if (cached) {
            this.nodeCache.delete(key);
            this.nodeCache.set(key, cached);
            return cached;
        }
        let pending = this.inFlightDirs.get(key);
        if (!pending) {
            pending = this.tree.listDirectory(node).then((entries) => {
                if (this.nodeCache.size >= this.nodeCacheSize) {
                    const oldest = this.nodeCache.keys().next().value;
                    if (oldest !== undefined) {
                        this.nodeCache.delete(oldest);
                    }
                }
                this.nodeCache.set(key, entries);
                return entries;
            }).finally(() => {
                this.inFlightDirs.delete(key);
            });
            this.inFlightDirs.set(key, pending);
        }
        if (!signal) {
            return pending;
        }
        return new Promise((resolve, reject) => {
            if (signal.aborted) {
                reject(signal.reason ?? new DOMException('The B-tree lookup was aborted', 'AbortError'));
                return;
            }
            const onAbort = () => {
                reject(signal.reason ?? new DOMException('The B-tree lookup was aborted', 'AbortError'));
            };
            signal.addEventListener('abort', onAbort, { once: true });
            pending.then((entries) => {
                signal.removeEventListener('abort', onAbort);
                resolve(entries);
            }, (error) => {
                signal.removeEventListener('abort', onAbort);
                reject(error);
            });
        });
    }
    // ============ String Value Methods (existing) ============
    async insert(root, key, value) {
        if (!root) {
            return this.createLeaf([[key, value]]);
        }
        const result = await this.insertRecursive(root, key, value);
        if (result.unchanged) {
            return root;
        }
        if (result.split) {
            return (await this.tree.putDirectory([
                treeEntry(escapeKey(result.split.leftFirstKey), result.split.left, 0, LinkType.Dir),
                treeEntry(escapeKey(result.split.rightFirstKey), result.split.right, 0, LinkType.Dir),
            ])).cid;
        }
        return result.cid;
    }
    async get(root, key) {
        let current = root;
        while (current) {
            const entries = await this.listDirectoryCached(current);
            if (this.isLeafNode(entries)) {
                const escapedKey = escapeKey(key);
                const entry = entries.find(e => e.name === escapedKey);
                if (!entry || entry.type !== LinkType.Blob)
                    return null;
                const data = await this.tree.readFile(entry.cid);
                if (!data)
                    return null;
                return textDecoder.decode(data);
            }
            const { child } = this.findChild(entries, key);
            current = child.cid;
        }
        return null;
    }
    // ============ CID Link Methods (new) ============
    /**
     * Insert a CID link into the tree.
     * Uses LinkType.File to store the target CID directly as a native link.
     * This enables natural deduplication and avoids JSON serialization.
     */
    async insertLink(root, key, targetCid, options = {}) {
        if (!root) {
            return this.createLeafWithLink([[key, targetCid]]);
        }
        const result = await this.insertLinkRecursive(root, key, targetCid, options.signal);
        if (result.unchanged) {
            return root;
        }
        if (result.split) {
            return (await this.tree.putDirectory([
                treeEntry(escapeKey(result.split.leftFirstKey), result.split.left, result.split.leftCount, LinkType.Dir),
                treeEntry(escapeKey(result.split.rightFirstKey), result.split.right, result.split.rightCount, LinkType.Dir),
            ])).cid;
        }
        return result.cid;
    }
    /**
     * Get a CID link from the tree.
     */
    async getLink(root, key, options = {}) {
        let current = root;
        while (current) {
            const entries = await this.listDirectoryCached(current, options.signal);
            if (this.isLeafNode(entries)) {
                const escapedKey = escapeKey(key);
                const entry = entries.find(e => e.name === escapedKey);
                if (!entry || entry.type !== LinkType.File)
                    return null;
                return entry.cid;
            }
            const { child } = this.findChild(entries, key);
            current = child.cid;
        }
        return null;
    }
    /**
     * Top-down wave-batched lookup of multiple CID link keys.
     * Reads each distinct internal/leaf node along the union of key paths at most
     * once, and invokes `onMatch` as soon as each leaf resolves.
     */
    async getLinks(root, keys, options = {}) {
        const results = new Map();
        if (!root || keys.length === 0) {
            return results;
        }
        options.signal?.throwIfAborted();
        const uniqueKeys = Array.from(new Set(keys));
        uniqueKeys.sort(compareKeys);
        const concurrency = Math.max(1, Math.trunc(options.concurrency ?? 16));
        let frontier = [{ cid: root, keys: uniqueKeys }];
        while (frontier.length > 0) {
            options.signal?.throwIfAborted();
            const nextFrontier = [];
            let nextIdx = 0;
            const width = Math.min(concurrency, frontier.length);
            const waveGroups = new Array(frontier.length);
            await Promise.all(Array.from({ length: width }, async () => {
                while (nextIdx < frontier.length) {
                    options.signal?.throwIfAborted();
                    const idx = nextIdx;
                    nextIdx += 1;
                    const item = frontier[idx];
                    const entries = await this.listDirectoryCached(item.cid, options.signal);
                    options.signal?.throwIfAborted();
                    if (this.isLeafNode(entries)) {
                        const byName = new Map();
                        for (const entry of entries) {
                            if (entry.type === LinkType.File) {
                                byName.set(entry.name, entry);
                            }
                        }
                        for (const key of item.keys) {
                            const entry = byName.get(escapeKey(key));
                            if (entry) {
                                results.set(key, entry.cid);
                                options.onMatch?.(key, entry.cid);
                            }
                        }
                        waveGroups[idx] = [];
                        continue;
                    }
                    const sorted = this.sortEntries(entries);
                    if (sorted.length === 0) {
                        waveGroups[idx] = [];
                        continue;
                    }
                    const childBuckets = new Map();
                    let childCursor = 0;
                    for (const key of item.keys) {
                        while (childCursor + 1 < sorted.length
                            && compareKeys(unescapeKey(sorted[childCursor + 1].name), key) <= 0) {
                            childCursor += 1;
                        }
                        let bucket = childBuckets.get(childCursor);
                        if (!bucket) {
                            bucket = [];
                            childBuckets.set(childCursor, bucket);
                        }
                        bucket.push(key);
                    }
                    const children = [];
                    for (const [childIdx, childKeys] of childBuckets) {
                        children.push({ cid: sorted[childIdx].cid, keys: childKeys });
                    }
                    waveGroups[idx] = children;
                }
            }));
            for (const group of waveGroups) {
                if (group) {
                    for (const child of group) {
                        nextFrontier.push(child);
                    }
                }
            }
            frontier = nextFrontier;
        }
        return results;
    }
    /**
     * Iterate all CID links in the tree.
     */
    async *linksEntries(root, options = {}) {
        if (!root)
            return;
        if (options.verifyCount === true) {
            yield* this.verifiedLinksEntries(root);
            return;
        }
        if ((options.maxParallel ?? 1) > 1 || options.signal) {
            yield* this.rangeLinks(root, undefined, undefined, options);
            return;
        }
        yield* this.traverseLinksInOrder(root);
    }
    /**
     * Range query for CID links in lexicographical key order `[start, end)`.
     */
    async *rangeLinks(root, start, end, options = {}) {
        for await (const [key, entry] of streamBTreeRangeEntries(this.rangeScanContext(LinkType.File), root, start, end, options)) {
            yield [key, entry.cid];
        }
    }
    /**
     * Iterate all CID links and throw if stored subtree counts disagree with
     * the number of yielded links. This protects callers from accepting a
     * partial traversal when a child node is unreadable or malformed.
     */
    async *verifiedLinksEntries(root) {
        if (!root)
            return;
        const expectedCount = await this.countReportedLinks(root);
        const yieldedCount = yield* this.traverseLinksInOrderVerified(root, expectedCount);
        if (expectedCount !== null && yieldedCount !== expectedCount) {
            throw new Error(`BTree link traversal yielded ${yieldedCount} links, expected ${expectedCount}`);
        }
    }
    /**
     * Prefix search for CID links.
     */
    async *prefixLinks(root, prefix, options = {}) {
        const endPrefix = incrementPrefix(prefix);
        yield* this.rangeLinks(root, prefix, endPrefix, options);
    }
    /**
     * Count CID links by walking the tree.
     * Uses stored subtree sizes when available, but may scan descendants when
     * older roots do not carry complete counts.
     */
    async countLinks(root) {
        return await this.scanLinks(root);
    }
    /**
     * Count CID links by walking the tree.
     */
    async scanLinks(root) {
        if (!root) {
            return 0;
        }
        return await this.countLinksRecursive(root, createLinkTraversalCache());
    }
    /**
     * Explicit count-scan alias for callers that need to make scan semantics
     * clear at the call site.
     */
    async scanLinkCount(root) {
        return await this.scanLinks(root);
    }
    /**
     * Read the stored CID-link count from the root node without scanning.
     * Returns null when the root was built by older code that does not store
     * complete subtree sizes.
     */
    async countStoredLinks(root) {
        if (!root) {
            return 0;
        }
        const entries = await this.tree.listDirectory(root);
        if (this.isLeafNode(entries)) {
            return this.countLinkEntries(entries);
        }
        let count = 0;
        for (const entry of entries) {
            const childCount = this.storedLinkSubtreeCount(entry);
            if (childCount === null) {
                return null;
            }
            count += childCount;
        }
        return count;
    }
    /**
     * Explicit no-scan reported-count alias. Returns null when the B-tree does
     * not carry complete stored subtree sizes.
     */
    async countReportedLinks(root) {
        return await this.countStoredLinks(root);
    }
    /**
     * Read the Nth CID link in sorted key order.
     */
    async getLinkEntryAt(root, ordinal) {
        if (!root || ordinal < 0) {
            return null;
        }
        return await this.getLinkEntryAtRecursive(root, Math.floor(ordinal), createLinkTraversalCache());
    }
    /**
     * Sample CID links uniformly by random ordinal.
     */
    async sampleLinks(root, limit, options = {}) {
        if (!root) {
            return [];
        }
        const effectiveLimit = Number.isFinite(limit) ? Math.max(0, Math.floor(limit)) : 0;
        if (effectiveLimit === 0) {
            return [];
        }
        const cache = createLinkTraversalCache();
        const totalCount = Number.isFinite(options.totalCount)
            ? Math.max(0, Math.floor(options.totalCount ?? 0))
            : await this.countLinksRecursive(root, cache);
        if (totalCount === 0) {
            return [];
        }
        const targetCount = Math.min(totalCount, effectiveLimit);
        const ordinals = sampleUniqueIntegers(totalCount, targetCount, options.random ?? Math.random);
        const results = [];
        for (const ordinal of ordinals) {
            const entry = await this.getLinkEntryAtRecursive(root, ordinal, cache);
            if (entry) {
                results.push(entry);
            }
        }
        return results;
    }
    /**
     * Merge two BTree roots with CID link values.
     *
     * Automatically merges the smaller tree into the larger one when stored
     * counts are available and skips shared subtrees with identical CIDs.
     */
    async mergeLinks(base, other, preferOther = false) {
        if (!other)
            return base;
        if (!base)
            return other;
        if (this.cidEquals(base, other))
            return base;
        const dirCache = new Map();
        const listCached = async (cid) => {
            const key = cidCacheKey(cid);
            const cached = dirCache.get(key);
            if (cached)
                return cached;
            const entries = await this.tree.listDirectory(cid);
            dirCache.set(key, entries);
            return entries;
        };
        let targetBase = base;
        let sourceOther = other;
        let effectivePreferOther = preferOther;
        const [baseCount, otherCount] = await Promise.all([
            this.countStoredLinksFromEntries(await listCached(base)),
            this.countStoredLinksFromEntries(await listCached(other)),
        ]);
        if (baseCount !== null && otherCount !== null) {
            if (otherCount === 0)
                return base;
            if (baseCount === 0)
                return other;
            if (baseCount < otherCount) {
                targetBase = other;
                sourceOther = base;
                effectivePreferOther = !preferOther;
            }
        }
        const changes = await this.collectDiffLinkEntries([{ cid: targetBase, min: null, max: null }], { cid: sourceOther, min: null, max: null }, 16, listCached);
        if (changes.length === 0)
            return targetBase;
        const nodes = await this.mergeLinkNode(targetBase, changes, effectivePreferOther, listCached);
        return this.finishBuiltNodes(nodes);
    }
    countStoredLinksFromEntries(entries) {
        if (this.isLeafNode(entries)) {
            return this.countLinkEntries(entries);
        }
        let count = 0;
        for (const entry of entries) {
            const childCount = this.storedLinkSubtreeCount(entry);
            if (childCount === null) {
                return null;
            }
            count += childCount;
        }
        return count;
    }
    async build(items) {
        return this.buildTree(items, (chunk) => this.createLeaf(chunk), false);
    }
    async buildLinks(items) {
        return this.buildTree(items, (chunk) => this.createLeafWithLink(chunk), true);
    }
    /**
     * Bulk-build from strictly increasing, unique entries without retaining the
     * complete input. Each tree level buffers at most one node beyond maxKeys.
     */
    async buildSortedAsync(items) {
        const levels = [];
        const leafEntries = [];
        const appendNode = async (level, node) => {
            const nodes = levels[level] ?? [];
            levels[level] = nodes;
            nodes.push(node);
            if (nodes.length <= this.maxKeys)
                return;
            const children = nodes.splice(0, this.maxKeys);
            await appendNode(level + 1, {
                firstKey: children[0].firstKey,
                cid: await this.createInternalNode(children),
                count: sumBuiltCounts(children),
            });
        };
        const flushLeaf = async () => {
            if (leafEntries.length === 0)
                return;
            const entries = leafEntries.splice(0, this.maxKeys);
            await appendNode(0, {
                firstKey: entries[0][0],
                cid: await this.createLeaf(entries),
                count: 0,
            });
        };
        let previousKey;
        for await (const entry of items) {
            const [key] = entry;
            if (previousKey !== undefined && compareKeys(previousKey, key) >= 0) {
                throw new Error('Sorted BTree entries must have strictly increasing unique keys');
            }
            previousKey = key;
            leafEntries.push(entry);
            if (leafEntries.length > this.maxKeys) {
                await flushLeaf();
            }
        }
        await flushLeaf();
        for (let level = 0; level < levels.length; level += 1) {
            const nodes = levels[level];
            if (!nodes || nodes.length === 0)
                continue;
            const hasHigherNodes = levels.slice(level + 1).some((higher) => higher.length > 0);
            if (!hasHigherNodes) {
                if (nodes.length === 1)
                    return nodes[0].cid;
                return await this.createInternalNode(nodes);
            }
            if (this.maxKeys >= 2 && nodes.length === 1) {
                const single = nodes.pop();
                await appendNode(level + 1, single);
                continue;
            }
            const children = nodes.splice(0);
            await appendNode(level + 1, {
                firstKey: children[0].firstKey,
                cid: await this.createInternalNode(children),
                count: sumBuiltCounts(children),
            });
        }
        return null;
    }
    async buildTree(items, createLeaf, preserveCounts) {
        const sorted = [...items];
        if (sorted.length === 0) {
            return null;
        }
        sorted.sort((left, right) => compareKeys(left[0], right[0]));
        const deduped = [];
        for (const [key, value] of sorted) {
            const last = deduped[deduped.length - 1];
            if (last && last[0] === key) {
                last[1] = value;
                continue;
            }
            deduped.push([key, value]);
        }
        const BUILD_CONCURRENCY = 16;
        const leafChunks = [];
        for (let index = 0; index < deduped.length; index += this.maxKeys) {
            leafChunks.push(deduped.slice(index, index + this.maxKeys));
        }
        let level = [];
        for (let offset = 0; offset < leafChunks.length; offset += BUILD_CONCURRENCY) {
            const batch = leafChunks.slice(offset, offset + BUILD_CONCURRENCY);
            const built = await Promise.all(batch.map(async (chunk) => ({
                firstKey: chunk[0][0],
                cid: await createLeaf(chunk),
                count: preserveCounts ? chunk.length : 0,
            })));
            level.push(...built);
        }
        while (level.length > 1) {
            const internalChunks = [];
            for (let index = 0; index < level.length; index += this.maxKeys) {
                internalChunks.push(level.slice(index, index + this.maxKeys));
            }
            const nextLevel = [];
            for (let offset = 0; offset < internalChunks.length; offset += BUILD_CONCURRENCY) {
                const batch = internalChunks.slice(offset, offset + BUILD_CONCURRENCY);
                const built = await Promise.all(batch.map(async (chunk) => (this.maxKeys >= 2 && chunk.length === 1
                    ? chunk[0]
                    : {
                        firstKey: chunk[0].firstKey,
                        cid: await this.createInternalNode(chunk),
                        count: sumBuiltCounts(chunk),
                    })));
                nextLevel.push(...built);
            }
            level = nextLevel;
        }
        return level[0]?.cid ?? null;
    }
    // ============ Private Link Helpers ============
    cidEquals(a, b) {
        if (a.hash.length !== b.hash.length)
            return false;
        if (!a.hash.every((byte, i) => byte === b.hash[i]))
            return false;
        if (!a.key && !b.key)
            return true;
        if (!a.key || !b.key)
            return false;
        if (a.key.length !== b.key.length)
            return false;
        return a.key.every((byte, i) => byte === b.key[i]);
    }
    async createLeafWithLink(items) {
        return (await this.tree.putDirectory(items.map(([key, cid]) => treeEntry(escapeKey(key), cid, 0, LinkType.File)))).cid;
    }
    async insertLinkRecursive(node, key, targetCid, signal) {
        const entries = await this.tree.listDirectory(node, signal);
        const isLeaf = this.isLeafNode(entries);
        if (isLeaf) {
            return this.insertLinkIntoLeaf(node, entries, key, targetCid);
        }
        return this.insertIntoInternal(node, entries, key, (child) => this.insertLinkRecursive(child, key, targetCid, signal), true);
    }
    async insertLinkIntoLeaf(node, entries, key, targetCid) {
        const escapedKey = escapeKey(key);
        const existing = entries.find((entry) => entry.name === escapedKey);
        if (existing?.type === LinkType.File && this.cidEquals(existing.cid, targetCid)) {
            return { cid: node, unchanged: true };
        }
        const newEntries = this.sortEntries([
            ...entries.filter((entry) => entry.name !== escapedKey),
            treeEntry(escapedKey, targetCid, 0, LinkType.File),
        ]);
        if (newEntries.length > this.maxKeys) {
            const split = await this.splitLeafWithLinksSorted(newEntries);
            return {
                cid: node,
                count: split.leftCount + split.rightCount,
                split,
            };
        }
        const newNode = (await this.tree.putDirectory(newEntries)).cid;
        return {
            cid: newNode,
            count: this.countLinkEntries(newEntries),
        };
    }
    async insertIntoInternal(node, entries, key, insert, preserveCounts) {
        const { child } = this.findChild(entries, key);
        const result = await insert(child.cid);
        if (result.unchanged) {
            return { cid: node, unchanged: true };
        }
        const newEntries = entries.filter((entry) => entry.name !== child.name);
        if (result.split) {
            newEntries.push(treeEntry(escapeKey(result.split.leftFirstKey), result.split.left, result.split.leftCount, LinkType.Dir), treeEntry(escapeKey(result.split.rightFirstKey), result.split.right, result.split.rightCount, LinkType.Dir));
        }
        else {
            if (this.maxKeys >= 2 && entries.length === 1) {
                return {
                    cid: result.cid,
                    count: preserveCounts ? result.count : 0,
                };
            }
            newEntries.push(treeEntry(child.name, result.cid, preserveCounts ? result.count : 0, LinkType.Dir));
        }
        const sortedEntries = this.sortEntries(newEntries);
        if (sortedEntries.length > this.maxKeys) {
            const split = await this.splitInternalSorted(sortedEntries, preserveCounts);
            return {
                cid: node,
                count: split.leftCount + split.rightCount,
                split,
            };
        }
        const newNode = (await this.tree.putDirectory(sortedEntries)).cid;
        return {
            cid: newNode,
            count: preserveCounts ? await this.countLinkEntriesOrSubtrees(sortedEntries) : 0,
        };
    }
    async splitLeafWithLinksSorted(sorted) {
        const mid = Math.floor(sorted.length / 2);
        const leftEntries = sorted.slice(0, mid);
        const rightEntries = sorted.slice(mid);
        const [left, right] = await Promise.all([
            this.tree.putDirectory(leftEntries),
            this.tree.putDirectory(rightEntries),
        ]);
        return {
            left: left.cid,
            right: right.cid,
            leftFirstKey: unescapeKey(leftEntries[0].name),
            rightFirstKey: unescapeKey(rightEntries[0].name),
            leftCount: this.countLinkEntries(leftEntries),
            rightCount: this.countLinkEntries(rightEntries),
        };
    }
    async *traverseLinksInOrder(node) {
        const entries = await this.tree.listDirectory(node);
        const isLeaf = this.isLeafNode(entries);
        const sorted = this.sortEntries(entries);
        if (isLeaf) {
            for (const entry of sorted) {
                if (entry.type === LinkType.File) {
                    yield [unescapeKey(entry.name), entry.cid];
                }
            }
        }
        else {
            for (const child of sorted) {
                yield* this.traverseLinksInOrder(child.cid);
            }
        }
    }
    async *traverseLinksInOrderVerified(node, expectedCount) {
        const entries = await this.tree.listDirectory(node);
        const isLeaf = this.isLeafNode(entries);
        const sorted = this.sortEntries(entries);
        let yieldedCount = 0;
        if (isLeaf) {
            for (const entry of sorted) {
                if (entry.type === LinkType.File) {
                    yieldedCount += 1;
                    yield [unescapeKey(entry.name), entry.cid];
                }
            }
        }
        else {
            for (const child of sorted) {
                const childExpectedCount = this.storedLinkSubtreeCount(child);
                const childYieldedCount = yield* this.traverseLinksInOrderVerified(child.cid, childExpectedCount);
                if (childExpectedCount !== null && childYieldedCount !== childExpectedCount) {
                    throw new Error(`BTree link subtree ${toHex(child.cid.hash)} yielded `
                        + `${childYieldedCount} links, expected ${childExpectedCount}`);
                }
                yieldedCount += childYieldedCount;
            }
        }
        if (expectedCount !== null && yieldedCount !== expectedCount) {
            throw new Error(`BTree link subtree ${toHex(node.hash)} yielded `
                + `${yieldedCount} links, expected ${expectedCount}`);
        }
        return yieldedCount;
    }
    rangeScanContext(entryType) {
        return {
            tree: this.tree,
            listDirectory: (node, signal) => this.listDirectoryCached(node, signal),
            entryType,
            isLeafNode: (entries) => this.isLeafNode(entries),
            sortEntries: (entries) => this.sortEntries(entries),
            unescapeKey,
            compareKeys,
            rangeFirstEntryIndex,
            rangeFirstChildIndex,
        };
    }
    async countLinksRecursive(node, cache) {
        const cacheKey = cidCacheKey(node);
        const cached = cache.counts.get(cacheKey);
        if (cached !== undefined) {
            return cached;
        }
        const entries = await this.listCachedEntries(node, cache);
        const count = this.isLeafNode(entries)
            ? this.countLinkEntries(entries)
            : (await Promise.all(entries.map(async (entry) => {
                const childCount = this.storedLinkSubtreeCount(entry);
                return childCount ?? await this.countLinksRecursive(entry.cid, cache);
            }))).reduce((sum, childCount) => sum + childCount, 0);
        cache.counts.set(cacheKey, count);
        return count;
    }
    countLinkEntries(entries) {
        return entries.filter((entry) => entry.type === LinkType.File).length;
    }
    storedLinkSubtreeCount(entry) {
        if (entry.type !== LinkType.Dir || !Number.isFinite(entry.size) || entry.size <= 0) {
            return null;
        }
        return Math.floor(entry.size);
    }
    async countLinkEntriesOrSubtrees(entries) {
        if (this.isLeafNode(entries)) {
            return this.countLinkEntries(entries);
        }
        const counts = await Promise.all(entries.map(async (entry) => {
            const childCount = this.storedLinkSubtreeCount(entry);
            return childCount ?? await this.countLinksRecursive(entry.cid, createLinkTraversalCache());
        }));
        return counts.reduce((sum, count) => sum + count, 0);
    }
    async getLinkEntryAtRecursive(node, ordinal, cache) {
        const entries = await this.listCachedEntries(node, cache);
        if (this.isLeafNode(entries)) {
            const links = entries.filter((entry) => entry.type === LinkType.File);
            const entry = links[ordinal];
            return entry ? [unescapeKey(entry.name), entry.cid] : null;
        }
        let remaining = ordinal;
        for (const entry of entries) {
            const childCount = this.storedLinkSubtreeCount(entry)
                ?? await this.countLinksRecursive(entry.cid, cache);
            if (remaining < childCount) {
                return await this.getLinkEntryAtRecursive(entry.cid, remaining, cache);
            }
            remaining -= childCount;
        }
        return null;
    }
    async listCachedEntries(node, cache) {
        const cacheKey = cidCacheKey(node);
        const cached = cache.entries.get(cacheKey);
        if (cached) {
            return cached;
        }
        const entries = this.sortEntries(await this.tree.listDirectory(node));
        cache.entries.set(cacheKey, entries);
        return entries;
    }
    // ============ Original Private Methods ============
    async insertRecursive(node, key, value) {
        const entries = await this.tree.listDirectory(node);
        const isLeaf = this.isLeafNode(entries);
        if (isLeaf) {
            return this.insertIntoLeaf(node, entries, key, value);
        }
        return this.insertIntoInternal(node, entries, key, (child) => this.insertRecursive(child, key, value), false);
    }
    async insertIntoLeaf(node, entries, key, value) {
        const escapedKey = escapeKey(key);
        const existing = entries.find((entry) => entry.name === escapedKey);
        if (existing?.type === LinkType.Blob) {
            const data = await this.tree.readFile(existing.cid);
            if (data && textDecoder.decode(data) === value) {
                return { cid: node, unchanged: true };
            }
        }
        const { cid, size } = await this.tree.putFile(textEncoder.encode(value));
        const newEntries = this.sortEntries([
            ...entries.filter((entry) => entry.name !== escapedKey),
            treeEntry(escapedKey, cid, size, LinkType.Blob),
        ]);
        if (newEntries.length > this.maxKeys) {
            return { cid: node, count: 0, split: await this.splitLeafSorted(newEntries) };
        }
        const newNode = (await this.tree.putDirectory(newEntries)).cid;
        return { cid: newNode, count: 0 };
    }
    async splitLeafSorted(sorted) {
        const mid = Math.floor(sorted.length / 2);
        const leftEntries = sorted.slice(0, mid);
        const rightEntries = sorted.slice(mid);
        const [left, right] = await Promise.all([
            this.tree.putDirectory(leftEntries.map((entry) => ({
                ...entry,
                type: LinkType.Blob,
            }))),
            this.tree.putDirectory(rightEntries.map((entry) => ({
                ...entry,
                type: LinkType.Blob,
            }))),
        ]);
        return {
            left: left.cid,
            right: right.cid,
            leftFirstKey: unescapeKey(leftEntries[0].name),
            rightFirstKey: unescapeKey(rightEntries[0].name),
            leftCount: 0,
            rightCount: 0,
        };
    }
    async splitInternalSorted(sorted, preserveCounts = false) {
        const mid = Math.floor(sorted.length / 2);
        const leftEntries = sorted.slice(0, mid);
        const rightEntries = sorted.slice(mid);
        const [leftCount, rightCount, left, right] = await Promise.all([
            preserveCounts ? this.countLinkEntriesOrSubtrees(leftEntries) : Promise.resolve(0),
            preserveCounts ? this.countLinkEntriesOrSubtrees(rightEntries) : Promise.resolve(0),
            this.tree.putDirectory(leftEntries.map((entry) => ({
                ...entry,
                size: preserveCounts ? entry.size : 0,
                type: LinkType.Dir,
            }))),
            this.tree.putDirectory(rightEntries.map((entry) => ({
                ...entry,
                size: preserveCounts ? entry.size : 0,
                type: LinkType.Dir,
            }))),
        ]);
        return {
            left: left.cid,
            right: right.cid,
            leftFirstKey: unescapeKey(leftEntries[0].name),
            rightFirstKey: unescapeKey(rightEntries[0].name),
            leftCount,
            rightCount,
        };
    }
    findChild(entries, key) {
        let minIndex = 0;
        let minKey = unescapeKey(entries[0].name);
        let bestLeIndex = compareKeys(minKey, key) <= 0 ? 0 : -1;
        let bestLeKey = bestLeIndex === 0 ? minKey : '';
        for (let i = 1; i < entries.length; i += 1) {
            const entryKey = unescapeKey(entries[i].name);
            if (compareKeys(entryKey, key) <= 0) {
                if (bestLeIndex === -1 || compareKeys(entryKey, bestLeKey) >= 0) {
                    bestLeIndex = i;
                    bestLeKey = entryKey;
                    continue;
                }
            }
            if (bestLeIndex === -1 && compareKeys(entryKey, minKey) < 0) {
                minIndex = i;
                minKey = entryKey;
            }
        }
        const index = bestLeIndex !== -1 ? bestLeIndex : minIndex;
        return { child: entries[index], childIndex: index };
    }
    sortEntries(entries) {
        const len = entries.length;
        if (len <= 1)
            return entries;
        let hasPercent = false;
        for (let i = 0; i < len; i += 1) {
            if (entries[i].name.includes('%')) {
                hasPercent = true;
                break;
            }
        }
        if (!hasPercent) {
            let sorted = true;
            for (let i = 1; i < len; i += 1) {
                if (compareKeys(entries[i - 1].name, entries[i].name) > 0) {
                    sorted = false;
                    break;
                }
            }
            if (sorted)
                return entries;
            return [...entries].sort((a, b) => compareKeys(a.name, b.name));
        }
        const unescaped = entries.map((entry) => unescapeKey(entry.name));
        let sorted = true;
        for (let i = 1; i < len; i += 1) {
            if (compareKeys(unescaped[i - 1], unescaped[i]) > 0) {
                sorted = false;
                break;
            }
        }
        if (sorted)
            return entries;
        const indices = Array.from({ length: len }, (_, i) => i);
        indices.sort((a, b) => compareKeys(unescaped[a], unescaped[b]));
        return indices.map((i) => entries[i]);
    }
    isLeafNode(entries) {
        // Leaf nodes contain values (Blob or File), internal nodes contain only Dir
        return entries.length === 0 || entries.some(e => e.type !== LinkType.Dir);
    }
    async createLeaf(items) {
        const entries = await Promise.all(items.map(async ([key, value]) => {
            const { cid, size } = await this.tree.putFile(textEncoder.encode(value));
            return treeEntry(escapeKey(key), cid, size, LinkType.Blob);
        }));
        return (await this.tree.putDirectory(entries)).cid;
    }
    async createInternalNode(children) {
        const entries = children.map((child) => treeEntry(escapeKey(child.firstKey), child.cid, child.count ?? 0, LinkType.Dir));
        return (await this.tree.putDirectory(entries)).cid;
    }
    async delete(root, key) {
        const entries = await this.tree.listDirectory(root);
        const isLeaf = this.isLeafNode(entries);
        if (isLeaf) {
            const escapedKey = escapeKey(key);
            const entryIndex = entries.findIndex(e => e.name === escapedKey);
            if (entryIndex === -1)
                return root;
            if (entries.length === 1)
                return null;
            const remaining = entries.filter((_, i) => i !== entryIndex);
            return (await this.tree.putDirectory(remaining)).cid;
        }
        const { child, childIndex } = this.findChild(entries, key);
        const newChild = await this.delete(child.cid, key);
        if (!newChild) {
            const remaining = entries.filter((_, i) => i !== childIndex);
            if (remaining.length === 0)
                return null;
            if (remaining.length === 1 && remaining[0].type === LinkType.Dir) {
                return remaining[0].cid;
            }
            return (await this.tree.putDirectory(remaining)).cid;
        }
        if (newChild === child.cid || this.cidEquals(newChild, child.cid)) {
            if (this.maxKeys >= 2 && entries.length === 1 && entries[0].type === LinkType.Dir) {
                return newChild;
            }
            return root;
        }
        if (this.maxKeys >= 2 && entries.length === 1) {
            return newChild;
        }
        const updated = entries.map((entry, i) => i === childIndex ? treeEntry(child.name, newChild, 0, LinkType.Dir) : entry);
        return (await this.tree.putDirectory(updated)).cid;
    }
    async *entries(root) {
        if (!root)
            return;
        yield* this.traverseInOrder(root);
    }
    async *traverseInOrder(node) {
        const entries = await this.tree.listDirectory(node);
        const isLeaf = this.isLeafNode(entries);
        const sorted = this.sortEntries(entries);
        if (isLeaf) {
            for (const entry of sorted) {
                if (entry.type !== LinkType.Blob)
                    continue;
                const data = await this.tree.readFile(entry.cid);
                if (data) {
                    yield [unescapeKey(entry.name), textDecoder.decode(data)];
                }
            }
        }
        else {
            for (const child of sorted) {
                yield* this.traverseInOrder(child.cid);
            }
        }
    }
    async *range(root, start, end, options = {}) {
        for await (const [key, entry] of streamBTreeRangeEntries(this.rangeScanContext(LinkType.Blob), root, start, end, options)) {
            const data = await this.tree.readFile(entry.cid);
            options.signal?.throwIfAborted();
            if (data) {
                yield [key, textDecoder.decode(data)];
            }
        }
    }
    async *prefix(root, prefix, options = {}) {
        const endPrefix = incrementPrefix(prefix);
        yield* this.range(root, prefix, endPrefix, options);
    }
    async merge(base, other, preferOther = false) {
        if (!other)
            return base;
        if (!base)
            return other;
        if (this.cidEquals(base, other))
            return base;
        const dirCache = new Map();
        const listCached = async (cid) => {
            const key = cidCacheKey(cid);
            const cached = dirCache.get(key);
            if (cached)
                return cached;
            const entries = await this.tree.listDirectory(cid);
            dirCache.set(key, entries);
            return entries;
        };
        const changes = await this.collectDiffStringEntries([{ cid: base, min: null, max: null }], { cid: other, min: null, max: null }, 16, listCached);
        if (changes.length === 0)
            return base;
        const nodes = await this.mergeStringNode(base, changes, preferOther, listCached);
        return this.finishBuiltNodes(nodes);
    }
    async collectDiffLinkEntries(baseNodes, otherNode, maxParallel, listDir) {
        if (baseNodes.some((candidate) => this.cidEquals(candidate.cid, otherNode.cid))) {
            return [];
        }
        const [rawOtherEntries, ...rawBaseEntriesList] = await Promise.all([
            listDir(otherNode.cid),
            ...baseNodes.map((candidate) => listDir(candidate.cid)),
        ]);
        const otherEntries = this.sortEntries(rawOtherEntries);
        if (otherEntries.length === 0) {
            return [];
        }
        if (this.isLeafNode(otherEntries)) {
            let baseLeafByKey = null;
            for (const rawBaseEntries of rawBaseEntriesList) {
                if (this.isLeafNode(rawBaseEntries)) {
                    if (!baseLeafByKey)
                        baseLeafByKey = new Map();
                    for (const entry of rawBaseEntries) {
                        if (entry.type === LinkType.File) {
                            baseLeafByKey.set(unescapeKey(entry.name), entry.cid);
                        }
                    }
                }
                else if (rawBaseEntries.some((entry) => entry.type === LinkType.Dir && this.cidEquals(entry.cid, otherNode.cid))) {
                    return [];
                }
            }
            const diff = [];
            for (const entry of otherEntries) {
                if (entry.type !== LinkType.File)
                    continue;
                const key = unescapeKey(entry.name);
                const existing = baseLeafByKey?.get(key);
                if (existing && this.cidEquals(existing, entry.cid))
                    continue;
                diff.push([key, entry.cid]);
            }
            return diff;
        }
        const baseChildren = [];
        const baseChildCids = new Set();
        for (let index = 0; index < baseNodes.length; index += 1) {
            const sortedBaseEntries = this.sortEntries(rawBaseEntriesList[index]);
            if (this.isLeafNode(sortedBaseEntries))
                continue;
            for (const child of expandInternalBounds(sortedBaseEntries, baseNodes[index])) {
                baseChildren.push(child);
                baseChildCids.add(cidCacheKey(child.cid));
            }
        }
        const otherChildren = expandInternalBounds(otherEntries, otherNode);
        const childResults = await mapWithConcurrency(otherChildren, maxParallel, async (otherChild) => {
            if (baseChildCids.has(cidCacheKey(otherChild.cid))) {
                return [];
            }
            const overlappingBase = baseChildren.filter((candidate) => boundedNodesOverlap(candidate, otherChild));
            if (overlappingBase.length === 0) {
                const collected = [];
                for await (const entry of this.linksEntries(otherChild.cid, { maxParallel })) {
                    collected.push(entry);
                }
                return collected;
            }
            return this.collectDiffLinkEntries(overlappingBase, otherChild, maxParallel, listDir);
        });
        return childResults.flat();
    }
    async collectDiffStringEntries(baseNodes, otherNode, maxParallel, listDir) {
        if (baseNodes.some((candidate) => this.cidEquals(candidate.cid, otherNode.cid))) {
            return [];
        }
        const [rawOtherEntries, ...rawBaseEntriesList] = await Promise.all([
            listDir(otherNode.cid),
            ...baseNodes.map((candidate) => listDir(candidate.cid)),
        ]);
        const otherEntries = this.sortEntries(rawOtherEntries);
        if (otherEntries.length === 0) {
            return [];
        }
        if (this.isLeafNode(otherEntries)) {
            let baseLeafByKey = null;
            for (const rawBaseEntries of rawBaseEntriesList) {
                if (this.isLeafNode(rawBaseEntries)) {
                    if (!baseLeafByKey)
                        baseLeafByKey = new Map();
                    for (const entry of rawBaseEntries) {
                        if (entry.type === LinkType.Blob) {
                            baseLeafByKey.set(unescapeKey(entry.name), entry.cid);
                        }
                    }
                }
                else if (rawBaseEntries.some((entry) => entry.type === LinkType.Dir && this.cidEquals(entry.cid, otherNode.cid))) {
                    return [];
                }
            }
            const toRead = [];
            for (const entry of otherEntries) {
                if (entry.type !== LinkType.Blob)
                    continue;
                const key = unescapeKey(entry.name);
                const existing = baseLeafByKey?.get(key);
                if (existing && this.cidEquals(existing, entry.cid))
                    continue;
                toRead.push([key, entry.cid]);
            }
            const readResults = await mapWithConcurrency(toRead, maxParallel, async ([key, cid]) => {
                const data = await this.tree.readFile(cid);
                return data ? [key, textDecoder.decode(data)] : null;
            });
            return readResults.filter((item) => item !== null);
        }
        const baseChildren = [];
        const baseChildCids = new Set();
        for (let index = 0; index < baseNodes.length; index += 1) {
            const sortedBaseEntries = this.sortEntries(rawBaseEntriesList[index]);
            if (this.isLeafNode(sortedBaseEntries))
                continue;
            for (const child of expandInternalBounds(sortedBaseEntries, baseNodes[index])) {
                baseChildren.push(child);
                baseChildCids.add(cidCacheKey(child.cid));
            }
        }
        const otherChildren = expandInternalBounds(otherEntries, otherNode);
        const childResults = await mapWithConcurrency(otherChildren, maxParallel, async (otherChild) => {
            if (baseChildCids.has(cidCacheKey(otherChild.cid))) {
                return [];
            }
            const overlappingBase = baseChildren.filter((candidate) => boundedNodesOverlap(candidate, otherChild));
            if (overlappingBase.length === 0) {
                const collected = [];
                for await (const entry of this.range(otherChild.cid, undefined, undefined, { maxParallel })) {
                    collected.push(entry);
                }
                return collected;
            }
            return this.collectDiffStringEntries(overlappingBase, otherChild, maxParallel, listDir);
        });
        return childResults.flat();
    }
    async mergeLinkNode(node, changes, preferOther, listDir = (cid) => this.tree.listDirectory(cid)) {
        const entries = this.sortEntries(await listDir(node));
        if (this.isLeafNode(entries)) {
            return this.mergeLinkLeaf(node, entries, changes, preferOther);
        }
        const work = partitionSortedChanges(entries, changes, true);
        const original = work.map(([child]) => child);
        const results = await Promise.all(work.map(([child, start, end]) => start === end
            ? Promise.resolve([child])
            : this.mergeLinkNode(child.cid, changes.slice(start, end), preferOther, listDir)));
        const children = results.flat();
        if (original.length >= 2 &&
            original.length <= this.maxKeys &&
            builtNodesEqual(original, children, this.cidEquals.bind(this))) {
            return [{
                    firstKey: original[0].firstKey,
                    cid: node,
                    count: sumBuiltCounts(original),
                }];
        }
        return this.buildBalancedInternalLevel(children);
    }
    async mergeLinkLeaf(node, entries, changes, preferOther) {
        const merged = [];
        let entryIdx = 0;
        let changeIdx = 0;
        let changed = false;
        while (entryIdx < entries.length || changeIdx < changes.length) {
            if (entryIdx < entries.length && changeIdx < changes.length) {
                const entry = entries[entryIdx];
                const entryKey = unescapeKey(entry.name);
                const [changeKey, changeCid] = changes[changeIdx];
                const cmp = compareKeys(entryKey, changeKey);
                if (cmp < 0) {
                    if (entry.type !== LinkType.File)
                        changed = true;
                    merged.push([entryKey, entry.cid]);
                    entryIdx += 1;
                }
                else if (cmp === 0) {
                    if (entry.type !== LinkType.File)
                        changed = true;
                    if (preferOther && !this.cidEquals(entry.cid, changeCid)) {
                        changed = true;
                        merged.push([changeKey, changeCid]);
                    }
                    else {
                        merged.push([entryKey, entry.cid]);
                    }
                    entryIdx += 1;
                    changeIdx += 1;
                }
                else {
                    changed = true;
                    merged.push([changeKey, changeCid]);
                    changeIdx += 1;
                }
            }
            else if (entryIdx < entries.length) {
                const entry = entries[entryIdx];
                if (entry.type !== LinkType.File)
                    changed = true;
                merged.push([unescapeKey(entry.name), entry.cid]);
                entryIdx += 1;
            }
            else {
                changed = true;
                merged.push(changes[changeIdx]);
                changeIdx += 1;
            }
        }
        if (merged.length === 0)
            return [];
        if (!changed && merged.length <= this.maxKeys) {
            return [{ firstKey: merged[0][0], cid: node, count: merged.length }];
        }
        const ranges = balancedChunkRanges(merged.length, this.maxKeys);
        return Promise.all(ranges.map(async ([start, end]) => {
            const chunk = merged.slice(start, end);
            return {
                firstKey: chunk[0][0],
                cid: await this.createLeafWithLink(chunk),
                count: chunk.length,
            };
        }));
    }
    async mergeStringNode(node, changes, preferOther, listDir = (cid) => this.tree.listDirectory(cid)) {
        const entries = this.sortEntries(await listDir(node));
        if (this.isLeafNode(entries)) {
            return this.mergeStringLeaf(node, entries, changes, preferOther);
        }
        const work = partitionSortedChanges(entries, changes, false);
        const original = work.map(([child]) => child);
        const results = await Promise.all(work.map(([child, start, end]) => start === end
            ? Promise.resolve([child])
            : this.mergeStringNode(child.cid, changes.slice(start, end), preferOther, listDir)));
        const children = results.flat();
        if (original.length >= 2 &&
            original.length <= this.maxKeys &&
            builtNodesEqual(original, children, this.cidEquals.bind(this))) {
            return [{
                    firstKey: original[0].firstKey,
                    cid: node,
                    count: 0,
                }];
        }
        return this.buildBalancedInternalLevel(children);
    }
    async mergeStringLeaf(node, entries, changes, preferOther) {
        const merged = [];
        let entryIdx = 0;
        let changeIdx = 0;
        let changed = false;
        while (entryIdx < entries.length || changeIdx < changes.length) {
            if (entryIdx < entries.length && changeIdx < changes.length) {
                const entry = entries[entryIdx];
                if (entry.type !== LinkType.Blob) {
                    entryIdx += 1;
                    changed = true;
                    continue;
                }
                const entryKey = unescapeKey(entry.name);
                const [changeKey, changeValue] = changes[changeIdx];
                const cmp = compareKeys(entryKey, changeKey);
                if (cmp < 0) {
                    merged.push([entryKey, entry]);
                    entryIdx += 1;
                }
                else if (cmp === 0) {
                    if (preferOther) {
                        const { cid, size } = await this.tree.putFile(textEncoder.encode(changeValue));
                        if (!this.cidEquals(entry.cid, cid) || entry.size !== size) {
                            changed = true;
                        }
                        merged.push([changeKey, treeEntry(escapeKey(changeKey), cid, size, LinkType.Blob)]);
                    }
                    else {
                        merged.push([entryKey, entry]);
                    }
                    entryIdx += 1;
                    changeIdx += 1;
                }
                else {
                    changed = true;
                    const { cid, size } = await this.tree.putFile(textEncoder.encode(changeValue));
                    merged.push([changeKey, treeEntry(escapeKey(changeKey), cid, size, LinkType.Blob)]);
                    changeIdx += 1;
                }
            }
            else if (entryIdx < entries.length) {
                const entry = entries[entryIdx];
                entryIdx += 1;
                if (entry.type !== LinkType.Blob) {
                    changed = true;
                    continue;
                }
                merged.push([unescapeKey(entry.name), entry]);
            }
            else {
                const [changeKey, changeValue] = changes[changeIdx];
                changeIdx += 1;
                changed = true;
                const { cid, size } = await this.tree.putFile(textEncoder.encode(changeValue));
                merged.push([changeKey, treeEntry(escapeKey(changeKey), cid, size, LinkType.Blob)]);
            }
        }
        if (merged.length === 0)
            return [];
        if (!changed && merged.length <= this.maxKeys) {
            return [{ firstKey: merged[0][0], cid: node, count: 0 }];
        }
        const ranges = balancedChunkRanges(merged.length, this.maxKeys);
        return Promise.all(ranges.map(async ([start, end]) => {
            const chunk = merged.slice(start, end);
            return {
                firstKey: chunk[0][0],
                cid: (await this.tree.putDirectory(chunk.map(([, entry]) => entry))).cid,
                count: 0,
            };
        }));
    }
    async buildBalancedInternalLevel(children) {
        if (this.maxKeys >= 2 && children.length <= 1) {
            return children;
        }
        const ranges = balancedChunkRanges(children.length, this.maxKeys);
        return Promise.all(ranges.map(async ([start, end]) => {
            const chunk = children.slice(start, end);
            if (this.maxKeys >= 2 && chunk.length === 1) {
                return chunk[0];
            }
            return {
                firstKey: chunk[0].firstKey,
                cid: await this.createInternalNode(chunk),
                count: sumBuiltCounts(chunk),
            };
        }));
    }
    async finishBuiltNodes(nodes) {
        let level = nodes;
        while (level.length > 1) {
            level = await this.buildBalancedInternalLevel(level);
        }
        return level[0]?.cid ?? null;
    }
}
function expandInternalBounds(sortedEntries, parent) {
    const children = [];
    for (let i = 0; i < sortedEntries.length; i += 1) {
        const entry = sortedEntries[i];
        if (entry.type !== LinkType.Dir)
            continue;
        children.push({
            cid: entry.cid,
            min: i === 0 ? parent.min : unescapeKey(entry.name),
            max: i + 1 < sortedEntries.length ? unescapeKey(sortedEntries[i + 1].name) : parent.max,
        });
    }
    return children;
}
function boundedNodesOverlap(left, right) {
    if (left.max !== null && right.min !== null && compareKeys(right.min, left.max) >= 0) {
        return false;
    }
    if (right.max !== null && left.min !== null && compareKeys(left.min, right.max) >= 0) {
        return false;
    }
    return true;
}
async function mapWithConcurrency(items, maxParallel, worker) {
    if (items.length === 0)
        return [];
    const limit = Math.max(1, Math.min(items.length, Math.floor(maxParallel)));
    const results = new Array(items.length);
    let nextIndex = 0;
    const runWorker = async () => {
        while (nextIndex < items.length) {
            const index = nextIndex;
            nextIndex += 1;
            results[index] = await worker(items[index], index);
        }
    };
    await Promise.all(Array.from({ length: limit }, () => runWorker()));
    return results;
}
function treeEntry(name, cid, size, type) {
    return { name, cid, size, type };
}
export function escapeKey(key) {
    if (!key.includes('%') && !key.includes('/') && !key.includes('\0')) {
        return key;
    }
    return key
        .replace(/%/g, '%25')
        .replace(/\//g, '%2F')
        .replace(/\0/g, '%00');
}
function createLinkTraversalCache() {
    return {
        entries: new Map(),
        counts: new Map(),
    };
}
function cidCacheKey(cid) {
    return `${toHex(cid.hash)}:${cid.key ? toHex(cid.key) : ''}`;
}
function sampleUniqueIntegers(total, limit, random) {
    const effectiveTotal = Number.isFinite(total) ? Math.max(0, Math.floor(total)) : 0;
    const effectiveLimit = Number.isFinite(limit)
        ? Math.min(effectiveTotal, Math.max(0, Math.floor(limit)))
        : effectiveTotal;
    if (effectiveTotal === 0 || effectiveLimit === 0) {
        return [];
    }
    if (effectiveLimit >= effectiveTotal) {
        return shuffleItems(Array.from({ length: effectiveTotal }, (_, index) => index), random);
    }
    const selected = new Set();
    let attempts = 0;
    const maxAttempts = Math.max(effectiveLimit * 8, 32);
    while (selected.size < effectiveLimit && attempts < maxAttempts) {
        selected.add(Math.floor(random() * effectiveTotal));
        attempts += 1;
    }
    if (selected.size < effectiveLimit) {
        const remaining = [];
        for (let index = 0; index < effectiveTotal; index += 1) {
            if (!selected.has(index)) {
                remaining.push(index);
            }
        }
        for (const index of shuffleItems(remaining, random)) {
            selected.add(index);
            if (selected.size >= effectiveLimit) {
                break;
            }
        }
    }
    return shuffleItems([...selected], random);
}
function shuffleItems(items, random) {
    const shuffled = [...items];
    for (let index = shuffled.length - 1; index > 0; index -= 1) {
        const swapIndex = Math.floor(random() * (index + 1));
        [shuffled[index], shuffled[swapIndex]] = [shuffled[swapIndex], shuffled[index]];
    }
    return shuffled;
}
export function unescapeKey(name) {
    if (!name.includes('%')) {
        return name;
    }
    return name
        .replace(/%2F/gi, '/')
        .replace(/%00/gi, '\0')
        .replace(/%25/g, '%');
}
function rangeFirstEntryIndex(sorted, start) {
    let low = 0;
    let high = sorted.length;
    while (low < high) {
        const mid = (low + high) >>> 1;
        if (compareKeys(unescapeKey(sorted[mid].name), start) < 0) {
            low = mid + 1;
        }
        else {
            high = mid;
        }
    }
    return low;
}
function rangeFirstChildIndex(sorted, start) {
    if (sorted.length <= 1)
        return 0;
    let low = 0;
    let high = sorted.length - 1;
    while (low < high) {
        const mid = (low + high) >>> 1;
        if (compareKeys(unescapeKey(sorted[mid + 1].name), start) <= 0) {
            low = mid + 1;
        }
        else {
            high = mid;
        }
    }
    return low;
}
function partitionSortedChanges(entries, changes, preserveCounts) {
    const work = [];
    let start = 0;
    for (let i = 0; i < entries.length; i += 1) {
        const entry = entries[i];
        let end;
        if (start === changes.length) {
            end = start;
        }
        else if (i + 1 < entries.length) {
            const nextKey = unescapeKey(entries[i + 1].name);
            let low = start;
            let high = changes.length;
            while (low < high) {
                const mid = (low + high) >>> 1;
                if (compareKeys(changes[mid][0], nextKey) < 0) {
                    low = mid + 1;
                }
                else {
                    high = mid;
                }
            }
            end = low;
        }
        else {
            end = changes.length;
        }
        work.push([
            {
                firstKey: unescapeKey(entry.name),
                cid: entry.cid,
                count: !preserveCounts
                    ? 0
                    : entry.type === LinkType.Dir && Number.isFinite(entry.size) && entry.size > 0
                        ? Math.floor(entry.size)
                        : null,
            },
            start,
            end,
        ]);
        start = end;
    }
    return work;
}
function sumBuiltCounts(children) {
    let sum = 0;
    for (const child of children) {
        if (child.count === null)
            return null;
        sum += child.count;
    }
    return sum;
}
function builtNodesEqual(original, updated, cidEquals) {
    if (original.length !== updated.length)
        return false;
    for (let i = 0; i < original.length; i += 1) {
        if (original[i].count !== updated[i].count ||
            original[i].firstKey !== updated[i].firstKey ||
            !cidEquals(original[i].cid, updated[i].cid)) {
            return false;
        }
    }
    return true;
}
function balancedChunkRanges(len, maxChunk) {
    if (len === 0)
        return [];
    const chunkCount = Math.ceil(len / maxChunk);
    const base = Math.floor(len / chunkCount);
    const extra = len % chunkCount;
    const ranges = [];
    let start = 0;
    for (let i = 0; i < chunkCount; i += 1) {
        const size = base + (i < extra ? 1 : 0);
        ranges.push([start, start + size]);
        start += size;
    }
    return ranges;
}
function compareKeys(left, right) {
    if (left === right)
        return 0;
    const leftLen = left.length;
    const rightLen = right.length;
    for (let i = 0; i < leftLen && i < rightLen; i += 1) {
        const a = left.charCodeAt(i);
        const b = right.charCodeAt(i);
        if (a !== b) {
            // UTF-8 byte order matches Unicode scalar value order. UTF-16 code units
            // agree below 0xD800, while surrogate pairs (U+10000+) sort after BMP
            // code points 0xE000..0xFFFF in UTF-8 even though their high surrogates
            // are 0xD800..0xDBFF.
            if (a < 0xd800 && b < 0xd800) {
                return a < b ? -1 : 1;
            }
            const cpA = left.codePointAt(i);
            const cpB = right.codePointAt(i);
            return cpA < cpB ? -1 : 1;
        }
    }
    return leftLen < rightLen ? -1 : 1;
}
function incrementPrefix(str) {
    if (str.length === 0)
        return str;
    const chars = Array.from(str);
    const last = chars.pop();
    let nextCodePoint = last.codePointAt(0) + 1;
    if (nextCodePoint === 0xd800) {
        nextCodePoint = 0xe000;
    }
    if (nextCodePoint > 0x10ffff) {
        return undefined;
    }
    return chars.join('') + String.fromCodePoint(nextCodePoint);
}
//# sourceMappingURL=btree.js.map