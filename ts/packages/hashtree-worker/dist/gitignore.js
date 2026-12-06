const MAX_GITIGNORE_PATTERNS = 2_000;
const MAX_PATTERN_LENGTH = 1_024;
export function parseGitignore(content) {
    const patterns = [];
    for (const line of content.split('\n')) {
        if (patterns.length >= MAX_GITIGNORE_PATTERNS)
            break;
        const trimmed = line.trim();
        if (!trimmed || trimmed.startsWith('#') || trimmed.length > MAX_PATTERN_LENGTH)
            continue;
        let pattern = trimmed;
        let negation = false;
        let directoryOnly = false;
        if (pattern.startsWith('!')) {
            negation = true;
            pattern = pattern.slice(1);
        }
        if (pattern.endsWith('/')) {
            directoryOnly = true;
            pattern = pattern.slice(0, -1);
        }
        const anchored = pattern.startsWith('/');
        if (anchored) {
            pattern = pattern.slice(1);
        }
        if (!pattern)
            continue;
        const normalizedGlob = collapseWildcards(pattern);
        patterns.push({
            pattern: trimmed,
            regex: patternToRegex(normalizedGlob, anchored),
            negation,
            directoryOnly,
            _matcher: compileMatcher(normalizedGlob, anchored),
        });
    }
    return patterns;
}
function collapseWildcards(pattern) {
    // Collapse runs of 3+ '*' to '**', and repeated '**/**/' to '**/' to avoid blowups.
    return pattern.replace(/\*{3,}/g, '**').replace(/(?:\*\*\/){2,}/g, '**/');
}
function safeCharClass(pattern, start, closeIdx) {
    const body = pattern.slice(start + 1, closeIdx);
    if (!body || body === '!' || body === '^') {
        return '\\[' + pattern.slice(start + 1, closeIdx).replace(/[.+^${}()|\\[\]]/g, '\\$&') + '\\]';
    }
    const normalizedBody = body.startsWith('!') ? `^${body.slice(1)}` : body;
    const candidate = `[${normalizedBody.replace(/\\/g, '\\\\')}]`;
    try {
        new RegExp(candidate);
        return candidate;
    }
    catch {
        return '\\[' + body.replace(/[.+^${}()|\\[\]]/g, '\\$&') + '\\]';
    }
}
function patternToRegex(pattern, anchored) {
    let regexStr = anchored ? '^' : '(^|/)';
    let i = 0;
    while (i < pattern.length) {
        const char = pattern[i];
        if (char === '*') {
            if (pattern[i + 1] === '*') {
                if (pattern[i + 2] === '/') {
                    regexStr += '(?:.*/)?';
                    i += 3;
                }
                else {
                    regexStr += '.*';
                    i += 2;
                }
            }
            else {
                regexStr += '[^/]*';
                i++;
            }
        }
        else if (char === '?') {
            regexStr += '[^/]';
            i++;
        }
        else if (char === '[') {
            const closeIdx = pattern.indexOf(']', i + 1);
            if (closeIdx !== -1) {
                regexStr += safeCharClass(pattern, i, closeIdx);
                i = closeIdx + 1;
            }
            else {
                regexStr += '\\[';
                i++;
            }
        }
        else if (char === '/') {
            regexStr += '/';
            i++;
        }
        else {
            regexStr += char.replace(/[.+^${}()|\\]/g, '\\$&');
            i++;
        }
    }
    regexStr += '(/.*)?$';
    try {
        return new RegExp(regexStr);
    }
    catch {
        return /(?!)/;
    }
}
const tokenCache = new Map();
function tokenizeGlob(glob) {
    const cached = tokenCache.get(glob);
    if (cached)
        return cached;
    const tokens = [];
    let i = 0;
    while (i < glob.length) {
        const ch = glob[i];
        if (ch === '*') {
            if (glob[i + 1] === '*') {
                if (glob[i + 2] === '/') {
                    tokens.push({ kind: 'globstarSlash' });
                    i += 3;
                }
                else {
                    tokens.push({ kind: 'globstar' });
                    i += 2;
                }
            }
            else {
                tokens.push({ kind: 'star' });
                i++;
            }
        }
        else if (ch === '?') {
            tokens.push({ kind: 'any' });
            i++;
        }
        else if (ch === '[') {
            const closeIdx = glob.indexOf(']', i + 1);
            if (closeIdx !== -1 && closeIdx > i + 1) {
                let pos = i + 1;
                let negated = false;
                if (glob[pos] === '!' || glob[pos] === '^') {
                    negated = true;
                    pos++;
                }
                let chars = '';
                const ranges = [];
                while (pos < closeIdx) {
                    if (pos + 2 < closeIdx && glob[pos + 1] === '-') {
                        const lo = glob.charCodeAt(pos);
                        const hi = glob.charCodeAt(pos + 2);
                        if (lo <= hi)
                            ranges.push([lo, hi]);
                        pos += 3;
                    }
                    else {
                        chars += glob[pos];
                        pos++;
                    }
                }
                tokens.push({ kind: 'class', negated, chars, ranges });
                i = closeIdx + 1;
            }
            else {
                tokens.push({ kind: 'lit', char: '[' });
                i++;
            }
        }
        else {
            tokens.push({ kind: 'lit', char: ch });
            i++;
        }
    }
    if (tokenCache.size >= 4096)
        tokenCache.clear();
    tokenCache.set(glob, tokens);
    return tokens;
}
function matchCharClass(token, ch) {
    const code = ch.charCodeAt(0);
    let matched = token.chars.includes(ch);
    if (!matched) {
        for (const [lo, hi] of token.ranges) {
            if (code >= lo && code <= hi) {
                matched = true;
                break;
            }
        }
    }
    return token.negated ? !matched : matched;
}
function hasGlobMeta(value) {
    return value.includes('*') || value.includes('?') || value.includes('[');
}
function extractRequiredLiterals(tokens) {
    const literals = [];
    let current = '';
    for (let i = 0; i < tokens.length; i++) {
        const tok = tokens[i];
        if (tok.kind === 'lit') {
            current += tok.char;
        }
        else if (current.length > 0) {
            literals.push(current);
            current = '';
        }
    }
    if (current.length > 0)
        literals.push(current);
    return literals;
}
function compileMatcher(glob, anchored) {
    if (!hasGlobMeta(glob)) {
        return { kind: 'literal', value: glob, anchored };
    }
    if (!anchored) {
        // '*.ext' or '**/*.ext'
        let suffixCandidate = null;
        if (glob.startsWith('**/*')) {
            suffixCandidate = glob.slice(4);
        }
        else if (glob.startsWith('*') && glob[1] !== '*') {
            suffixCandidate = glob.slice(1);
        }
        if (suffixCandidate !== null && !suffixCandidate.includes('/') && !hasGlobMeta(suffixCandidate)) {
            return { kind: 'suffix', suffix: suffixCandidate, suffixSlash: `${suffixCandidate}/` };
        }
        // '.env*'
        if (glob.endsWith('*') && !glob.endsWith('**')) {
            const prefixCandidate = glob.slice(0, -1);
            if (prefixCandidate.length > 0 && !prefixCandidate.includes('/') && !hasGlobMeta(prefixCandidate)) {
                return { kind: 'prefix', prefix: prefixCandidate, slashPrefix: `/${prefixCandidate}` };
            }
        }
    }
    // 'tmp/**' or '/tmp/**'
    if (glob.endsWith('/**')) {
        const lit = glob.slice(0, -3);
        if (lit.length > 0 && !hasGlobMeta(lit)) {
            return { kind: 'dirGlobstar', litSlash: `${lit}/`, slashLitSlash: `/${lit}/`, anchored };
        }
    }
    const tokens = tokenizeGlob(glob);
    return {
        kind: 'dp',
        tokens,
        requiredLiterals: extractRequiredLiterals(tokens),
        anchored,
    };
}
/**
 * Polynomial-time single-pass DP matcher for `glob` against `text`.
 * When `anchored` is false, seeds every segment start (0 and index after each '/') in one pass.
 * Matches when `glob` consumes all of `text` or stops right before a `/`.
 * Immune to ReDoS regardless of wildcard repetition.
 */
let dpPrev = new Uint8Array(256);
let dpNext = new Uint8Array(256);
function matchGlobDp(tokens, text, anchored) {
    const n = text.length;
    if (dpPrev.length <= n) {
        const size = Math.max(n + 1, dpPrev.length * 2);
        dpPrev = new Uint8Array(size);
        dpNext = new Uint8Array(size);
    }
    let prev = dpPrev;
    let next = dpNext;
    prev.fill(0, 0, n + 1);
    prev[0] = 1;
    if (!anchored) {
        for (let j = 0; j < n; j++) {
            if (text.charCodeAt(j) === 47)
                prev[j + 1] = 1;
        }
    }
    for (let t = 0; t < tokens.length; t++) {
        const tok = tokens[t];
        next.fill(0, 0, n + 1);
        if (tok.kind === 'globstar') {
            let seen = 0;
            for (let j = 0; j <= n; j++) {
                if (prev[j])
                    seen = 1;
                if (seen)
                    next[j] = 1;
            }
        }
        else if (tok.kind === 'globstarSlash') {
            // Matches zero chars, OR any chars ending with '/'
            let seen = 0;
            for (let j = 0; j <= n; j++) {
                if (prev[j]) {
                    next[j] = 1;
                    seen = 1;
                }
                if (seen && j > 0 && text.charCodeAt(j - 1) === 47) {
                    next[j] = 1;
                }
            }
        }
        else if (tok.kind === 'star') {
            let active = 0;
            for (let j = 0; j <= n; j++) {
                if (j > 0 && text.charCodeAt(j - 1) === 47)
                    active = 0;
                if (prev[j])
                    active = 1;
                if (active)
                    next[j] = 1;
            }
        }
        else if (tok.kind === 'any') {
            for (let j = 0; j < n; j++) {
                if (prev[j] && text.charCodeAt(j) !== 47) {
                    next[j + 1] = 1;
                }
            }
        }
        else if (tok.kind === 'class') {
            for (let j = 0; j < n; j++) {
                if (prev[j] && matchCharClass(tok, text[j])) {
                    next[j + 1] = 1;
                }
            }
        }
        else {
            const targetCode = tok.char.charCodeAt(0);
            for (let j = 0; j < n; j++) {
                if (prev[j] && text.charCodeAt(j) === targetCode) {
                    next[j + 1] = 1;
                }
            }
        }
        const tmp = prev;
        prev = next;
        next = tmp;
    }
    // Matches entire path (j === n) or a directory prefix followed by '/' (text[j] === '/')
    if (prev[n])
        return true;
    for (let j = 0; j < n; j++) {
        if (prev[j] && text.charCodeAt(j) === 47)
            return true;
    }
    return false;
}
function testPattern(item, normalizedPath) {
    const matcher = item._matcher;
    if (!matcher) {
        return item.regex.test(normalizedPath);
    }
    switch (matcher.kind) {
        case 'literal': {
            const value = matcher.value;
            if (matcher.anchored) {
                return (normalizedPath === value ||
                    (normalizedPath.startsWith(value) && normalizedPath.charCodeAt(value.length) === 47));
            }
            let idx = normalizedPath.indexOf(value);
            while (idx !== -1) {
                const beforeOk = idx === 0 || normalizedPath.charCodeAt(idx - 1) === 47;
                const end = idx + value.length;
                const afterOk = end === normalizedPath.length || normalizedPath.charCodeAt(end) === 47;
                if (beforeOk && afterOk)
                    return true;
                idx = normalizedPath.indexOf(value, idx + 1);
            }
            return false;
        }
        case 'suffix':
            return (normalizedPath.endsWith(matcher.suffix) ||
                normalizedPath.includes(matcher.suffixSlash));
        case 'prefix':
            return (normalizedPath.startsWith(matcher.prefix) ||
                normalizedPath.includes(matcher.slashPrefix));
        case 'dirGlobstar':
            return matcher.anchored
                ? normalizedPath.startsWith(matcher.litSlash)
                : normalizedPath.startsWith(matcher.litSlash) || normalizedPath.includes(matcher.slashLitSlash);
        case 'dp': {
            const lits = matcher.requiredLiterals;
            let pos = 0;
            for (let i = 0; i < lits.length; i++) {
                const lit = lits[i];
                const found = normalizedPath.indexOf(lit, pos);
                if (found === -1)
                    return false;
                pos = found + lit.length;
            }
            return matchGlobDp(matcher.tokens, normalizedPath, matcher.anchored);
        }
    }
}
function isNormalizedIgnored(normalizedPath, isDirectory, patterns) {
    let ignored = false;
    for (let i = 0; i < patterns.length; i++) {
        const item = patterns[i];
        if (item.directoryOnly && !isDirectory)
            continue;
        if (testPattern(item, normalizedPath)) {
            ignored = !item.negation;
        }
    }
    return ignored;
}
export function isIgnored(path, isDirectory, patterns) {
    const normalized = path.includes('\\') ? path.replace(/\\/g, '/') : path;
    return isNormalizedIgnored(normalized, isDirectory, patterns);
}
export function filterByGitignore(files, patterns) {
    const included = [];
    const excluded = [];
    const dirIgnoreCache = new Map();
    for (let f = 0; f < files.length; f++) {
        const file = files[f];
        const rawPath = file.relativePath;
        const path = rawPath.includes('\\') ? rawPath.replace(/\\/g, '/') : rawPath;
        let parentIgnored = false;
        let slashIdx = path.indexOf('/');
        while (slashIdx !== -1) {
            const parentPath = path.slice(0, slashIdx);
            let cached = dirIgnoreCache.get(parentPath);
            if (cached === undefined) {
                cached = isNormalizedIgnored(parentPath, true, patterns);
                dirIgnoreCache.set(parentPath, cached);
            }
            if (cached) {
                parentIgnored = true;
                break;
            }
            slashIdx = path.indexOf('/', slashIdx + 1);
        }
        if (parentIgnored || isNormalizedIgnored(path, false, patterns)) {
            excluded.push(file);
        }
        else {
            included.push(file);
        }
    }
    return { included, excluded };
}
export const DEFAULT_IGNORE_PATTERNS = parseGitignore(`
# Common OS files
.DS_Store
Thumbs.db
`);
//# sourceMappingURL=gitignore.js.map