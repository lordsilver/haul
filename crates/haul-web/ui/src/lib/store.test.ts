import { describe, expect, it } from 'vitest';
import type { State } from '@/lib/bindings/State';
import { applyProgress } from '@/lib/store';
import { archive, item } from '@/test/data';

describe('applyProgress', () => {
  it('patches only changed items and archives while preserving untouched references', () => {
    const p1 = item({
      id: 'p1',
      status: 'downloading',
      list: 'active',
      size: 1000,
      done: 200,
      speed: 50,
      archive: 'arc-1',
    });
    const p2 = item({
      id: 'p2',
      status: 'queued',
      list: 'active',
      size: 1000,
      done: 0,
      speed: 0,
      archive: 'arc-1',
    });
    const other = item({
      id: 'other',
      status: 'done',
      list: 'done',
      size: 500,
      done: 500,
      speed: 0,
    });
    const a1 = archive({
      key: 'arc-1',
      ids: ['p1', 'p2'],
      size: 2000,
      done: 200,
      speed: 50,
      share: 0.1,
    });
    const a2 = archive({
      key: 'arc-2',
      ids: ['other'],
      size: 500,
      done: 500,
      speed: 0,
      share: 1,
      complete: true,
    });
    const prev = {
      speed: 50,
      items: [p1, p2, other],
      archives: [a1, a2],
      counts: {
        left: 1800,
        passing: { now: 1, queued: 2, oldest_wait_secs: 10 },
      },
    } as unknown as State;

    const next = applyProgress(prev, {
      speed: 120,
      oldest_pass_wait_secs: 75,
      items: [{ id: 'p1', done: 600, speed: 120, extract_progress: null }],
    });

    expect(next).not.toBe(prev);
    expect(next.speed).toBe(120);
    expect(next.items[0]?.done).toBe(600);
    expect(next.items[0]?.speed).toBe(120);
    // Untouched items and archives keep their exact object references.
    expect(next.items[1]).toBe(p2);
    expect(next.items[2]).toBe(other);
    expect(next.archives[1]).toBe(a2);
    // Affected archive recalculates done, speed, and share.
    expect(next.archives[0]?.done).toBe(600);
    expect(next.archives[0]?.speed).toBe(120);
    expect(next.archives[0]?.share).toBeCloseTo(0.3);
    // Counts left and oldest pass wait update accurately.
    expect(next.counts.left).toBe(1400);
    expect(next.counts.passing.oldest_wait_secs).toBe(75);

    // Identical tick returns the exact same state object (no React render).
    const same = applyProgress(next, {
      speed: 120,
      oldest_pass_wait_secs: 75,
      items: [{ id: 'p1', done: 600, speed: 120, extract_progress: null }],
    });
    expect(same).toBe(next);
  });
});
