export function comparePostSearchV5Strings(left, right) {
    return left < right ? -1 : left > right ? 1 : 0;
}
export function postSearchV5Object(value, label) {
    if (!value || typeof value !== 'object' || Array.isArray(value)) {
        throw new Error(`Invalid post-search v5 ${label}`);
    }
    return value;
}
export function assertPostSearchV5ExactKeys(value, expected, label) {
    const keys = Object.keys(value).sort(comparePostSearchV5Strings);
    if (JSON.stringify(keys) !== JSON.stringify([...expected].sort(comparePostSearchV5Strings))) {
        throw new Error(`Invalid post-search v5 ${label} fields`);
    }
}
export function postSearchV5Integer(value, label) {
    if (!Number.isSafeInteger(value) || value < 0) {
        throw new Error(`Invalid post-search v5 ${label}`);
    }
    return value;
}
export function postSearchV5PositiveInteger(value, label) {
    const parsed = postSearchV5Integer(value, label);
    if (parsed === 0) {
        throw new Error(`Invalid post-search v5 ${label}`);
    }
    return parsed;
}
export function postSearchV5PositiveNumber(value, label) {
    if (typeof value !== 'number' || !Number.isFinite(value) || value <= 0) {
        throw new Error(`Invalid post-search v5 ${label}`);
    }
    return value;
}
export function postSearchV5BoundedNumber(value, minimum, maximum, label) {
    if (typeof value !== 'number' || !Number.isFinite(value)
        || value < minimum || value > maximum) {
        throw new Error(`Invalid post-search v5 ${label}`);
    }
    return value;
}
export function postSearchV5NonEmptyString(value, label) {
    if (typeof value !== 'string' || value.length === 0) {
        throw new Error(`Invalid post-search v5 ${label}`);
    }
    return value;
}
export function assertPostSearchV5PublicCid(cid, label) {
    if (!(cid?.hash instanceof Uint8Array) || cid.hash.length !== 32 || cid.key !== undefined) {
        throw new Error(`Invalid public post-search v5 ${label} CID`);
    }
}
export function equalPostSearchV5Bytes(left, right) {
    if (left.length !== right.length) {
        return false;
    }
    let difference = 0;
    for (let index = 0; index < left.length; index += 1) {
        difference |= left[index] ^ right[index];
    }
    return difference === 0;
}
export function parsePostSearchV5JsonObject(raw, label) {
    try {
        return postSearchV5Object(JSON.parse(raw), label);
    }
    catch (error) {
        if (error instanceof SyntaxError) {
            throw new Error(`Invalid post-search v5 ${label} JSON`);
        }
        throw error;
    }
}
export function parsePostSearchV5JsonArray(raw, label) {
    let value;
    try {
        value = JSON.parse(raw);
    }
    catch {
        throw new Error(`Invalid post-search v5 ${label} JSON`);
    }
    if (!Array.isArray(value)) {
        throw new Error(`Invalid post-search v5 ${label}`);
    }
    return value;
}
//# sourceMappingURL=postSearchV5RunValidation.js.map