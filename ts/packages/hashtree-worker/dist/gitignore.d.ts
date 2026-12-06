type FastMatcher = {
    kind: 'literal';
    value: string;
    anchored: boolean;
} | {
    kind: 'suffix';
    suffix: string;
    suffixSlash: string;
} | {
    kind: 'prefix';
    prefix: string;
    slashPrefix: string;
} | {
    kind: 'dirGlobstar';
    litSlash: string;
    slashLitSlash: string;
    anchored: boolean;
} | {
    kind: 'dp';
    tokens: GlobToken[];
    requiredLiterals: string[];
    anchored: boolean;
};
export interface GitignorePattern {
    pattern: string;
    regex: RegExp;
    negation: boolean;
    directoryOnly: boolean;
    /** Internal precompiled polynomial-time matcher for ReDoS-free matching. */
    _matcher?: FastMatcher;
}
export declare function parseGitignore(content: string): GitignorePattern[];
type GlobToken = {
    kind: 'globstarSlash';
} | {
    kind: 'globstar';
} | {
    kind: 'star';
} | {
    kind: 'any';
} | {
    kind: 'class';
    negated: boolean;
    chars: string;
    ranges: Array<[number, number]>;
} | {
    kind: 'lit';
    char: string;
};
export declare function isIgnored(path: string, isDirectory: boolean, patterns: GitignorePattern[]): boolean;
export declare function filterByGitignore<T extends {
    relativePath: string;
}>(files: T[], patterns: GitignorePattern[]): {
    included: T[];
    excluded: T[];
};
export declare const DEFAULT_IGNORE_PATTERNS: GitignorePattern[];
export {};
//# sourceMappingURL=gitignore.d.ts.map