import { describe, expect, it } from 'vitest';
import { resolvePublishLabels } from '../src/publishLabels.js';

describe('resolvePublishLabels', () => {
  it('merges current, explicit, and git labels in order without duplicates', () => {
    expect(resolvePublishLabels({
      currentLabels: ['drive', 'git'],
      explicitLabels: ['docs', 'drive'],
      includeGitLabel: true,
    })).toEqual(['drive', 'git', 'docs']);
  });

  it('appends git label when requested and omits empty strings', () => {
    expect(resolvePublishLabels({
      currentLabels: ['', 'video'],
      includeGitLabel: true,
    })).toEqual(['video', 'git']);
  });

  it('returns undefined when no labels are present', () => {
    expect(resolvePublishLabels()).toBeUndefined();
    expect(resolvePublishLabels({ currentLabels: [], explicitLabels: [''] })).toBeUndefined();
  });
});
