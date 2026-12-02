const TOKEN_PATTERN = /#([\p{L}\p{N}\p{M}_]+)|[\p{L}\p{N}][\p{L}\p{N}\p{M}]*(?:['’][\p{L}\p{N}\p{M}]+)*/gu;

export const POST_SEARCH_MIN_EXPANSION_TERM_LENGTH = 3;
export const POST_SEARCH_MAX_EXPANSION_TERM_LENGTH = 24;
export const POST_SEARCH_MAX_EXPANDED_TERMS = 8;
export const POST_SEARCH_MAX_PREFIX_TERMS_READ = 24;

function parseRoutingQueryTerms(query: string): string[] {
  const normalized = query.normalize('NFKC').toLowerCase().replace(/’/g, "'");
  const seen = new Set<string>();
  const terms: string[] = [];
  for (const match of normalized.matchAll(TOKEN_PATTERN)) {
    const token = match[1] ? `#${match[1]}` : match[0];
    if (!token || seen.has(token)) {continue;}
    seen.add(token);
    terms.push(token);
  }
  return terms;
}

/** Return the one normalized term eligible for conservative vocabulary recovery. */
export function postSearchExpansionTerm(
  query: string,
  operator: 'or' | 'and',
): string | null {
  if (operator !== 'or') {return null;}
  const terms = parseRoutingQueryTerms(query);
  const parsedTerm = terms[0];
  if (terms.length !== 1 || !parsedTerm || !isExpandablePlainQuery(query, parsedTerm)) {
    return null;
  }
  const length = [...parsedTerm].length;
  return length >= POST_SEARCH_MIN_EXPANSION_TERM_LENGTH
    && length <= POST_SEARCH_MAX_EXPANSION_TERM_LENGTH
    ? parsedTerm
    : null;
}

function isExpandablePlainQuery(query: string, parsedTerm: string): boolean {
  if (parsedTerm.startsWith('#') || /["“”#]/u.test(query)) {
    return false;
  }
  const normalized = query.normalize('NFKC').toLowerCase().replace(/’/g, "'").trim();
  return normalized === parsedTerm;
}

/** Bounded deletions/transpositions that can be checked with exact vocabulary lookups. */
export function postSearchOneEditDirectCandidates(term: string): string[] {
  const characters = [...term];
  const candidates = new Set<string>();
  for (let index = 0; index < characters.length; index += 1) {
    const deleted = [...characters.slice(0, index), ...characters.slice(index + 1)].join('');
    if ([...deleted].length >= POST_SEARCH_MIN_EXPANSION_TERM_LENGTH) {
      candidates.add(deleted);
    }
    if (index + 1 < characters.length && characters[index] !== characters[index + 1]) {
      const transposed = [...characters];
      [transposed[index], transposed[index + 1]] = [transposed[index + 1]!, transposed[index]!];
      candidates.add(transposed.join(''));
    }
  }
  return [...candidates].sort(compareStrings);
}

export function isPostSearchOneEditApart(left: string, right: string): boolean {
  const a = [...left];
  const b = [...right];
  if (Math.abs(a.length - b.length) > 1 || (a.length === 0 && b.length === 0)) {
    return false;
  }
  if (a.length === b.length) {
    const differences: number[] = [];
    for (let index = 0; index < a.length; index += 1) {
      if (a[index] !== b[index]) {
        differences.push(index);
      }
      if (differences.length > 2) {
        return false;
      }
    }
    return differences.length === 1
      || (differences.length === 2
        && differences[1] === differences[0]! + 1
        && a[differences[0]!] === b[differences[1]!]
        && a[differences[1]!] === b[differences[0]!]);
  }
  const shorter = a.length < b.length ? a : b;
  const longer = a.length < b.length ? b : a;
  let shortIndex = 0;
  let longIndex = 0;
  let skipped = false;
  while (shortIndex < shorter.length && longIndex < longer.length) {
    if (shorter[shortIndex] === longer[longIndex]) {
      shortIndex += 1;
      longIndex += 1;
      continue;
    }
    if (skipped) {
      return false;
    }
    skipped = true;
    longIndex += 1;
  }
  return true;
}

/** Deduplicate and rank expansion terms identically across catalog formats and runs. */
export function rankPostSearchExpansionCandidates(
  prefix: string,
  candidates: Iterable<string>,
): string[] {
  return [...new Set(candidates)]
    .sort(compareExpansionCandidates(prefix))
    .slice(0, POST_SEARCH_MAX_EXPANDED_TERMS);
}

function compareExpansionCandidates(prefix: string): (left: string, right: string) => number {
  return (left, right) => {
    const leftPrefix = left.startsWith(prefix) ? 0 : 1;
    const rightPrefix = right.startsWith(prefix) ? 0 : 1;
    return leftPrefix - rightPrefix
      || [...left].length - [...right].length
      || compareStrings(left, right);
  };
}

function compareStrings(left: string, right: string): number {
  return left < right ? -1 : left > right ? 1 : 0;
}
