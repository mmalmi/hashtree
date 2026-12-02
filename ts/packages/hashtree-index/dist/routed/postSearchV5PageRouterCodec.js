import { nhashDecode, nhashEncode, sha256, } from '@hashtree/core';
import { POST_SEARCH_V5_PACKED_PAGE_FORMAT, POST_SEARCH_V5_PACKED_PAGE_MAX_BYTES, POST_SEARCH_V5_PACKED_PAGE_MAX_ENTRIES, POST_SEARCH_V5_PACKED_PAGE_MAX_KEY_BYTES, } from './postSearchV5PackedPage.js';
export const POST_SEARCH_V5_PAGE_ROUTER_FORMAT = 'iris-social/post-search-v5-page-router@1';
export const POST_SEARCH_V5_PAGE_ROUTER_MAX_METADATA_BYTES = 1_048_576;
export const POST_SEARCH_V5_PAGE_ROUTER_MAX_CHILDREN = 128;
export const POST_SEARCH_V5_PAGE_ROUTER_MAX_HEIGHT = 52;
const encoder = new TextEncoder();
const decoder = new TextDecoder('utf-8', { fatal: true });
export function leafIndex(pageKind, children) {
    assertOrderedChildren(children);
    return {
        format: POST_SEARCH_V5_PAGE_ROUTER_FORMAT,
        packedPageFormat: POST_SEARCH_V5_PACKED_PAGE_FORMAT,
        pageKind,
        kind: 'leaf',
        height: 0,
        minKey: children[0].minKey,
        maxKey: children.at(-1).maxKey,
        pageCount: children.length,
        routerNodeCount: 2,
        reachableNodeCount: children.length + 2,
        children,
    };
}
export function internalIndex(pageKind, children) {
    assertOrderedChildren(children);
    const height = children[0].height + 1;
    if (height > POST_SEARCH_V5_PAGE_ROUTER_MAX_HEIGHT
        || children.some((child) => child.height !== height - 1)) {
        throw new Error('Post-search v5 page router child heights are inconsistent');
    }
    return {
        format: POST_SEARCH_V5_PAGE_ROUTER_FORMAT,
        packedPageFormat: POST_SEARCH_V5_PACKED_PAGE_FORMAT,
        pageKind,
        kind: 'internal',
        height,
        minKey: children[0].minKey,
        maxKey: children.at(-1).maxKey,
        pageCount: sum(children, 'pageCount'),
        routerNodeCount: safeAdd(2, sum(children, 'routerNodeCount')),
        reachableNodeCount: safeAdd(2, sum(children, 'reachableNodeCount')),
        children,
    };
}
export function parseIndex(bytes) {
    const text = decodeUtf8(bytes, 'router metadata');
    let raw;
    try {
        raw = JSON.parse(text);
    }
    catch {
        throw new Error('Invalid post-search v5 page router metadata JSON');
    }
    if (!isRecord(raw) || raw.kind !== 'leaf' && raw.kind !== 'internal') {
        throw new Error('Invalid post-search v5 page router metadata schema');
    }
    assertExactKeys(raw, [
        'format', 'packedPageFormat', 'pageKind', 'kind', 'height', 'minKey', 'maxKey',
        'pageCount', 'routerNodeCount', 'reachableNodeCount', 'children',
    ], 'metadata');
    if (raw.format !== POST_SEARCH_V5_PAGE_ROUTER_FORMAT
        || raw.packedPageFormat !== POST_SEARCH_V5_PACKED_PAGE_FORMAT
        || !isPageKind(raw.pageKind)
        || !Array.isArray(raw.children)
        || raw.children.length < 1
        || raw.children.length > POST_SEARCH_V5_PAGE_ROUTER_MAX_CHILDREN) {
        throw new Error('Invalid post-search v5 page router metadata format or children');
    }
    const index = raw.kind === 'leaf' ? parseLeafIndex(raw) : parseInternalIndex(raw);
    if (!equalBytes(encodeIndex(index), bytes)) {
        throw new Error('Post-search v5 page router metadata is not canonical');
    }
    return index;
}
function parseLeafIndex(raw) {
    if (raw.height !== 0) {
        throw new Error('Post-search v5 page router leaf height is invalid');
    }
    const children = raw.children.map(parseWirePage);
    const canonical = leafIndex(checkedPageKind(raw.pageKind), children);
    assertDeclaredIndex(raw, canonical);
    return canonical;
}
function parseInternalIndex(raw) {
    const children = raw.children.map(parseWireNode);
    const canonical = internalIndex(checkedPageKind(raw.pageKind), children);
    assertDeclaredIndex(raw, canonical);
    return canonical;
}
function parseWirePage(value, index) {
    if (!isRecord(value)) {
        throw new Error(`Invalid post-search v5 routed page descriptor at ${index}`);
    }
    assertExactKeys(value, ['minKey', 'maxKey', 'root', 'byteLength', 'entryCount'], `page descriptor ${index}`);
    const descriptor = {
        minKey: boundedKey(value.minKey, `page ${index} minimum`),
        maxKey: boundedKey(value.maxKey, `page ${index} maximum`),
        root: nhashEncode(publicCid(value.root, `page ${index} root`)),
        byteLength: boundedInteger(value.byteLength, 1, POST_SEARCH_V5_PACKED_PAGE_MAX_BYTES, `page ${index} byteLength`),
        entryCount: boundedInteger(value.entryCount, 1, POST_SEARCH_V5_PACKED_PAGE_MAX_ENTRIES, `page ${index} entryCount`),
    };
    if (compareText(descriptor.minKey, descriptor.maxKey) > 0) {
        throw new Error(`Post-search v5 page ${index} minimum exceeds maximum`);
    }
    return descriptor;
}
function parseWireNode(value, index) {
    if (!isRecord(value)) {
        throw new Error(`Invalid post-search v5 router child descriptor at ${index}`);
    }
    assertExactKeys(value, [
        'minKey', 'maxKey', 'root', 'height', 'pageCount', 'routerNodeCount',
        'reachableNodeCount',
    ], `node descriptor ${index}`);
    const descriptor = {
        minKey: boundedKey(value.minKey, `node ${index} minimum`),
        maxKey: boundedKey(value.maxKey, `node ${index} maximum`),
        root: nhashEncode(publicCid(value.root, `node ${index} root`)),
        height: boundedInteger(value.height, 0, POST_SEARCH_V5_PAGE_ROUTER_MAX_HEIGHT, `node ${index} height`),
        pageCount: positiveInteger(value.pageCount, `node ${index} pageCount`),
        routerNodeCount: positiveInteger(value.routerNodeCount, `node ${index} routerNodeCount`),
        reachableNodeCount: positiveInteger(value.reachableNodeCount, `node ${index} reachableNodeCount`),
    };
    if (compareText(descriptor.minKey, descriptor.maxKey) > 0) {
        throw new Error(`Post-search v5 node ${index} minimum exceeds maximum`);
    }
    return descriptor;
}
function assertDeclaredIndex(raw, canonical) {
    for (const key of [
        'pageKind', 'height', 'minKey', 'maxKey', 'pageCount', 'routerNodeCount',
        'reachableNodeCount',
    ]) {
        if (raw[key] !== canonical[key]) {
            throw new Error(`Post-search v5 page router declared ${key} is inconsistent`);
        }
    }
}
function assertOrderedChildren(children) {
    if (children.length < 1 || children.length > POST_SEARCH_V5_PAGE_ROUTER_MAX_CHILDREN) {
        throw new Error('Post-search v5 page router child count is invalid');
    }
    let previous;
    for (const child of children) {
        boundedKey(child.minKey, 'child minimum');
        boundedKey(child.maxKey, 'child maximum');
        if (compareText(child.minKey, child.maxKey) > 0
            || previous && compareText(previous.maxKey, child.minKey) >= 0) {
            throw new Error('Post-search v5 page router children overlap or are out of order');
        }
        previous = child;
    }
}
export function assertNodeDescriptor(index, expected) {
    for (const key of [
        'pageKind', 'height', 'minKey', 'maxKey', 'pageCount', 'routerNodeCount',
        'reachableNodeCount',
    ]) {
        if (index[key] !== expected[key]) {
            throw new Error(`Post-search v5 page router child ${key} does not match its bound link`);
        }
    }
}
export function assertExpected(summary, expected) {
    for (const key of [
        'pageKind', 'height', 'minKey', 'maxKey', 'pageCount', 'routerNodeCount',
        'reachableNodeCount',
    ]) {
        if (expected[key] !== undefined && expected[key] !== summary[key]) {
            throw new Error(`Post-search v5 page router expected ${key} does not match`);
        }
    }
}
export function nodeSummary(root, index) {
    return {
        root,
        pageKind: index.pageKind,
        minKey: index.minKey,
        maxKey: index.maxKey,
        height: index.height,
        pageCount: index.pageCount,
        routerNodeCount: index.routerNodeCount,
        reachableNodeCount: index.reachableNodeCount,
    };
}
export function toWirePage(descriptor) {
    return {
        minKey: descriptor.minKey,
        maxKey: descriptor.maxKey,
        root: nhashEncode(descriptor.root),
        byteLength: descriptor.byteLength,
        entryCount: descriptor.entryCount,
    };
}
export function fromWirePage(descriptor) {
    return {
        minKey: descriptor.minKey,
        maxKey: descriptor.maxKey,
        root: publicCid(descriptor.root, 'page root'),
        byteLength: descriptor.byteLength,
        entryCount: descriptor.entryCount,
    };
}
export function toWireNode(summary) {
    return {
        minKey: summary.minKey,
        maxKey: summary.maxKey,
        root: nhashEncode(summary.root),
        height: summary.height,
        pageCount: summary.pageCount,
        routerNodeCount: summary.routerNodeCount,
        reachableNodeCount: summary.reachableNodeCount,
    };
}
export function fromWireNode(descriptor, pageKind) {
    return {
        root: publicCid(descriptor.root, 'router child root'),
        pageKind,
        minKey: descriptor.minKey,
        maxKey: descriptor.maxKey,
        height: descriptor.height,
        pageCount: descriptor.pageCount,
        routerNodeCount: descriptor.routerNodeCount,
        reachableNodeCount: descriptor.reachableNodeCount,
    };
}
export function canEncodeLeaf(pageKind, children) {
    return children.length <= POST_SEARCH_V5_PAGE_ROUTER_MAX_CHILDREN
        && encodedLength(leafIndex(pageKind, children.map(toWirePage)))
            <= POST_SEARCH_V5_PAGE_ROUTER_MAX_METADATA_BYTES;
}
export function canEncodeInternal(children) {
    if (children.length === 0) {
        return false;
    }
    return children.length <= POST_SEARCH_V5_PAGE_ROUTER_MAX_CHILDREN
        && encodedLength(internalIndex(children[0].pageKind, children.map(toWireNode)))
            <= POST_SEARCH_V5_PAGE_ROUTER_MAX_METADATA_BYTES;
}
export function encodeIndex(index) {
    const bytes = encoder.encode(JSON.stringify(index));
    if (bytes.length > POST_SEARCH_V5_PAGE_ROUTER_MAX_METADATA_BYTES) {
        throw new Error('Post-search v5 page router metadata exceeds 1 MiB');
    }
    return bytes;
}
export const ROUTER_INDEX_ENVELOPE_OVERHEAD_BYTES = 512;
export function wireJsonByteLength(value) {
    return encoder.encode(JSON.stringify(value)).length;
}
function encodedLength(index) {
    return encoder.encode(JSON.stringify(index)).length;
}
export function childName(kind, index) {
    return `${kind === 'leaf' ? 'page' : 'node'}-${index.toString().padStart(3, '0')}`;
}
export function containingChild(children, key) {
    let low = 0;
    let high = children.length - 1;
    while (low <= high) {
        const middle = (low + high) >>> 1;
        const child = children[middle];
        if (compareText(key, child.minKey) < 0) {
            high = middle - 1;
        }
        else if (compareText(key, child.maxKey) > 0) {
            low = middle + 1;
        }
        else {
            return middle;
        }
    }
    return -1;
}
export function intersects(leftMin, leftMax, rightMin, rightMax) {
    return compareText(leftMax, rightMin) >= 0 && compareText(leftMin, rightMax) <= 0;
}
export async function readPublicBlock(store, root, maximum, label) {
    assertPublicCid(root, label);
    const bytes = await store.get(root.hash);
    if (!bytes) {
        throw new Error(`Missing post-search v5 ${label} block`);
    }
    if (bytes.length > maximum) {
        throw new Error(`Post-search v5 ${label} block exceeds its byte bound`);
    }
    const actual = await sha256(bytes);
    if (!equalBytes(actual, root.hash)) {
        throw new Error(`Post-search v5 ${label} block hash mismatch`);
    }
    return bytes;
}
export function assertCanonicalLink(link) {
    if (!(link.hash instanceof Uint8Array) || link.hash.length !== 32
        || link.key !== undefined || typeof link.name !== 'string'
        || !Number.isSafeInteger(link.size) || link.size < 0
        || link.meta !== undefined) {
        throw new Error('Post-search v5 page router contains an invalid or encrypted link');
    }
}
export function assertPublicCid(value, label) {
    if (!isRecord(value) || !(value.hash instanceof Uint8Array) || value.hash.length !== 32) {
        throw new Error(`Invalid post-search v5 ${label} CID`);
    }
    if (value.key !== undefined) {
        throw new Error(`Encrypted post-search v5 ${label} CIDs are unsupported`);
    }
    return { hash: new Uint8Array(value.hash) };
}
export function publicCid(value, label) {
    if (typeof value !== 'string') {
        return assertPublicCid(value, label);
    }
    let decoded;
    try {
        decoded = nhashDecode(value);
    }
    catch {
        throw new Error(`Invalid post-search v5 ${label} nhash`);
    }
    return assertPublicCid(decoded, label);
}
export function boundedKey(value, label) {
    if (typeof value !== 'string' || value.length === 0) {
        throw new Error(`Invalid post-search v5 ${label}`);
    }
    const bytes = encoder.encode(value);
    if (bytes.length > POST_SEARCH_V5_PACKED_PAGE_MAX_KEY_BYTES
        || decodeUtf8(bytes, label) !== value) {
        throw new Error(`Post-search v5 ${label} exceeds its canonical key bound`);
    }
    return value;
}
export function queryKey(value, label) {
    return boundedKey(value, label);
}
export function boundedInteger(value, minimum, maximum, label) {
    if (!Number.isSafeInteger(value)
        || value < minimum
        || value > maximum) {
        throw new Error(`Invalid post-search v5 ${label}`);
    }
    return value;
}
function positiveInteger(value, label) {
    return boundedInteger(value, 1, Number.MAX_SAFE_INTEGER, label);
}
function sum(values, key) {
    return values.reduce((total, value) => safeAdd(total, value[key]), 0);
}
export function safeAdd(left, right) {
    const result = left + right;
    if (!Number.isSafeInteger(result)) {
        throw new Error('Post-search v5 page router count exceeds safe integer capacity');
    }
    return result;
}
function decodeUtf8(bytes, label) {
    try {
        const value = decoder.decode(bytes);
        if (!equalBytes(encoder.encode(value), bytes)) {
            throw new Error('noncanonical');
        }
        return value;
    }
    catch {
        throw new Error(`Invalid UTF-8 in post-search v5 ${label}`);
    }
}
function assertExactKeys(value, expected, label) {
    const actual = Object.keys(value).sort();
    const wanted = [...expected].sort();
    if (actual.length !== wanted.length
        || actual.some((key, index) => key !== wanted[index])) {
        throw new Error(`Post-search v5 page router ${label} has missing or unbound fields`);
    }
}
export async function* asAsync(values) {
    if (!values || typeof values !== 'object'
        || !(Symbol.iterator in values) && !(Symbol.asyncIterator in values)) {
        throw new Error('Post-search v5 page router descriptors are not iterable');
    }
    for await (const value of values) {
        yield value;
    }
}
export function isRecord(value) {
    return typeof value === 'object' && value !== null && !Array.isArray(value);
}
function isPageKind(value) {
    return value === 'documents' || value === 'postings'
        || value === 'terms' || value === 'visibility';
}
export function checkedPageKind(value) {
    if (!isPageKind(value)) {
        throw new Error(`Invalid post-search v5 page router kind: ${String(value)}`);
    }
    return value;
}
export function compareText(left, right) {
    return left < right ? -1 : left > right ? 1 : 0;
}
export function equalBytes(left, right) {
    if (left.length !== right.length) {
        return false;
    }
    let difference = 0;
    for (let index = 0; index < left.length; index += 1) {
        difference |= left[index] ^ right[index];
    }
    return difference === 0;
}
//# sourceMappingURL=postSearchV5PageRouterCodec.js.map