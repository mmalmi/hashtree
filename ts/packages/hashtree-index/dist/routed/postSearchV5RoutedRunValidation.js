import { sha256 } from '@hashtree/core';
const decoder = new TextDecoder('utf-8', { fatal: true });
export function isPostSearchV5RoutedRecord(value) {
    return typeof value === 'object' && value !== null && !Array.isArray(value);
}
export function postSearchV5RoutedObject(value, label) {
    if (!isPostSearchV5RoutedRecord(value)) {
        throw new Error(`Invalid post-search v5 routed ${label}`);
    }
    return value;
}
export function postSearchV5RoutedNonEmptyString(value, label) {
    if (typeof value !== 'string' || value.length === 0) {
        throw new Error(`Invalid post-search v5 routed ${label}`);
    }
    return value;
}
export function postSearchV5RoutedNonNegativeInteger(value, label) {
    if (!Number.isSafeInteger(value) || value < 0) {
        throw new Error(`Invalid post-search v5 routed ${label}`);
    }
    return value;
}
export function postSearchV5RoutedPositiveInteger(value, label) {
    const parsed = postSearchV5RoutedNonNegativeInteger(value, label);
    if (parsed === 0) {
        throw new Error(`Invalid post-search v5 routed ${label}`);
    }
    return parsed;
}
export function postSearchV5RoutedPositiveNumber(value, label) {
    if (typeof value !== 'number' || !Number.isFinite(value) || value <= 0) {
        throw new Error(`Invalid post-search v5 routed ${label}`);
    }
    return value;
}
export function postSearchV5RoutedBoundedNumber(value, minimum, maximum, label) {
    if (typeof value !== 'number' || !Number.isFinite(value)
        || value < minimum || value > maximum) {
        throw new Error(`Invalid post-search v5 routed ${label}`);
    }
    return value;
}
export function addPostSearchV5Routed(left, right, label) {
    const result = left + right;
    if (!Number.isSafeInteger(result)) {
        throw new Error(`Post-search v5 routed ${label} exceeds capacity`);
    }
    return result;
}
export function samePostSearchV5RoutedStrings(left, right) {
    return left.length === right.length && left.every((value, index) => value === right[index]);
}
export function samePostSearchV5RoutedNumbers(left, right) {
    return left.length === right.length && left.every((value, index) => value === right[index]);
}
export function comparePostSearchV5RoutedText(left, right) {
    return left < right ? -1 : left > right ? 1 : 0;
}
export function equalPostSearchV5RoutedBytes(left, right) {
    if (left.length !== right.length) {
        return false;
    }
    let difference = 0;
    for (let index = 0; index < left.length; index += 1) {
        difference |= left[index] ^ right[index];
    }
    return difference === 0;
}
export function assertPostSearchV5RoutedExactKeys(value, expected, label) {
    const keys = Object.keys(value).sort(comparePostSearchV5RoutedText);
    const wanted = [...expected].sort(comparePostSearchV5RoutedText);
    if (!samePostSearchV5RoutedStrings(keys, wanted)) {
        throw new Error(`Invalid post-search v5 routed ${label} fields`);
    }
}
export function postSearchV5RoutedPublicCid(value, label) {
    if (!isPostSearchV5RoutedRecord(value)
        || !(value.hash instanceof Uint8Array)
        || value.hash.length !== 32) {
        throw new Error(`Invalid post-search v5 routed ${label} CID`);
    }
    if (value.key !== undefined) {
        throw new Error(`Encrypted post-search v5 routed ${label} CIDs are unsupported`);
    }
    return { hash: new Uint8Array(value.hash) };
}
export async function readPostSearchV5RoutedPublicBlock(store, root, maximum, label) {
    const cid = postSearchV5RoutedPublicCid(root, label);
    const bytes = await store.get(cid.hash);
    if (!bytes) {
        throw new Error(`Missing post-search v5 routed ${label} block`);
    }
    if (bytes.length > maximum) {
        throw new Error(`Post-search v5 routed ${label} exceeds its byte bound`);
    }
    const actual = await sha256(bytes);
    if (!equalPostSearchV5RoutedBytes(actual, cid.hash)) {
        throw new Error(`Post-search v5 routed ${label} hash mismatch`);
    }
    return bytes;
}
export function assertPostSearchV5RoutedCanonicalLink(link) {
    if (!(link.hash instanceof Uint8Array) || link.hash.length !== 32
        || link.key !== undefined || typeof link.name !== 'string' || !link.name
        || !Number.isSafeInteger(link.size) || link.size < 0 || link.meta !== undefined) {
        throw new Error('Post-search v5 routed run contains an invalid or encrypted link');
    }
}
export function assertPostSearchV5RoutedExactLinkNames(links, expected) {
    const names = links.map((link) => link.name).sort(comparePostSearchV5RoutedText);
    const wanted = [...expected].sort(comparePostSearchV5RoutedText);
    if (!samePostSearchV5RoutedStrings(names, wanted)) {
        throw new Error('Post-search v5 routed run has missing or unbound root links');
    }
}
export function assertPostSearchV5RoutedCanonicalRaw(raw, canonical, label) {
    if (raw !== canonical) {
        throw new Error(`Post-search v5 routed ${label} is not canonical`);
    }
}
export function parsePostSearchV5RoutedJsonObject(bytes, label) {
    try {
        return postSearchV5RoutedObject(JSON.parse(decoder.decode(bytes)), label);
    }
    catch (error) {
        if (error instanceof SyntaxError) {
            throw new Error(`Invalid post-search v5 routed ${label} JSON`);
        }
        throw error;
    }
}
//# sourceMappingURL=postSearchV5RoutedRunValidation.js.map