import { describe, expect, it } from 'vitest';
import { parseReleaseNotes } from '@/components/release-notes';

describe('parseReleaseNotes', () => {
  it('splits headings, lists and paragraphs', () => {
    const md = [
      '## Changes',
      '',
      '- First item with `code`',
      '- Second item',
      '',
      '1. Step one',
      '2. Step two',
      '',
      'A paragraph',
      'continued here.',
    ].join('\n');
    expect(parseReleaseNotes(md)).toEqual([
      { kind: 'heading', text: 'Changes' },
      { kind: 'ul', items: ['First item with `code`', 'Second item'] },
      { kind: 'ol', items: ['Step one', 'Step two'] },
      { kind: 'p', text: 'A paragraph continued here.' },
    ]);
  });
});
