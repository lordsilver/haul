import { describe, expect, it } from 'vitest';
import type { HostView } from '@/lib/bindings/HostView';
import type { State } from '@/lib/bindings/State';
import { applyProgress, applyProgressTick, applyState } from '@/lib/store';
import { archive, item } from '@/test/data';

function makeState(over: Partial<State> = {}): State {
  const p1 = item({
    id: 'p1',
    status: 'downloading',
    list: 'active',
    size: 1000,
    done: 200,
    speed: 50,
    archive: 'arc-1',
    host: 'host.example',
  });
  const p2 = item({
    id: 'p2',
    status: 'queued',
    list: 'active',
    size: 1000,
    done: 0,
    speed: 0,
    archive: 'arc-1',
    host: 'host.example',
  });
  const other = item({
    id: 'other',
    status: 'done',
    list: 'done',
    size: 500,
    done: 500,
    speed: 0,
    host: 'other.example',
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
  const h1 = { name: 'host.example', speed: 50, bytes: 200 } as HostView;
  const h2 = { name: 'other.example', speed: 0, bytes: 500 } as HostView;
  return {
    rev: 10,
    speed: 50,
    items: [p1, p2, other],
    archives: [a1, a2],
    hosts: [h1, h2],
    wrappers: [],
    wrapper_cards: [],
    counts: {
      left: 1800,
      passing: { now: 1, queued: 2, oldest_wait_secs: 10 },
    },
    ...over,
  } as unknown as State;
}

describe('applyProgress', () => {
  it('patches changed items, engine-derived archives, hosts, and counts while preserving untouched references', () => {
    const prev = makeState();
    const p2 = prev.items[1];
    const other = prev.items[2];
    const a2 = prev.archives[1];
    const h2 = prev.hosts[1];

    const next = applyProgress(prev, {
      rev: 10,
      seq: 1,
      speed: 120,
      left: 1400,
      oldest_pass_wait_secs: 75,
      items: [{ id: 'p1', done: 600, speed: 120, extract_progress: null }],
      archives: [{ key: 'arc-1', done: 600, speed: 120, share: 0.3, extract_progress: null }],
      hosts: [{ name: 'host.example', speed: 120, bytes: 600 }],
    });

    expect(next).not.toBe(prev);
    expect(next.speed).toBe(120);
    expect(next.items[0]?.done).toBe(600);
    expect(next.items[0]?.speed).toBe(120);
    // Untouched items, archives, and hosts keep their exact object references.
    expect(next.items[1]).toBe(p2);
    expect(next.items[2]).toBe(other);
    expect(next.archives[1]).toBe(a2);
    expect(next.hosts[1]).toBe(h2);
    // Affected archive and host update from engine-computed telemetry.
    expect(next.archives[0]?.done).toBe(600);
    expect(next.archives[0]?.speed).toBe(120);
    expect(next.archives[0]?.share).toBeCloseTo(0.3);
    expect(next.hosts[0]?.bytes).toBe(600);
    expect(next.hosts[0]?.speed).toBe(120);
    // Counts left and oldest pass wait update accurately.
    expect(next.counts.left).toBe(1400);
    expect(next.counts.passing.oldest_wait_secs).toBe(75);

    // Identical tick with higher seq returns the exact same state object (no React render).
    const same = applyProgress(
      next,
      {
        rev: 10,
        seq: 2,
        speed: 120,
        left: 1400,
        oldest_pass_wait_secs: 75,
        items: [{ id: 'p1', done: 600, speed: 120, extract_progress: null }],
        archives: [{ key: 'arc-1', done: 600, speed: 120, share: 0.3, extract_progress: null }],
        hosts: [{ name: 'host.example', speed: 120, bytes: 600 }],
      },
      1,
    );
    expect(same).toBe(next);
  });

  it('discards obsolete progress ticks after a completed snapshot advances rev', () => {
    // 1. Progress at rev 10 (600 bytes).
    const s0 = makeState({ rev: 10 });
    const r1 = applyProgressTick(
      s0,
      {
        rev: 10,
        seq: 1,
        speed: 100,
        left: 1400,
        oldest_pass_wait_secs: 10,
        items: [{ id: 'p1', done: 600, speed: 100, extract_progress: null }],
        archives: [{ key: 'arc-1', done: 600, speed: 100, share: 0.3, extract_progress: null }],
        hosts: [{ name: 'host.example', speed: 100, bytes: 600 }],
      },
      0,
    );
    expect(r1.applied).toBe(true);
    expect(r1.state.items[0]?.done).toBe(600);

    // 2. Full snapshot arrives at rev 11 with p1 completed (1000 bytes, speed 0).
    const completed = makeState({
      rev: 11,
      speed: 0,
      items: [
        item({
          id: 'p1',
          status: 'done',
          list: 'done',
          size: 1000,
          done: 1000,
          speed: 0,
          archive: 'arc-1',
        }),
        ...r1.state.items.slice(1),
      ],
    });
    const s2 = applyState(r1.state, completed);
    expect(s2.rev).toBe(11);
    expect(s2.items[0]?.done).toBe(1000);
    expect(s2.items[0]?.speed).toBe(0);

    // 3. Delayed older progress tick from rev 10 (800 bytes, nonzero speed) MUST be discarded.
    const r3 = applyProgressTick(
      s2,
      {
        rev: 10,
        seq: 2,
        speed: 90,
        left: 1200,
        oldest_pass_wait_secs: 11,
        items: [{ id: 'p1', done: 800, speed: 90, extract_progress: null }],
        archives: [{ key: 'arc-1', done: 800, speed: 90, share: 0.4, extract_progress: null }],
        hosts: [{ name: 'host.example', speed: 90, bytes: 800 }],
      },
      0,
    );
    expect(r3.applied).toBe(false);
    expect(r3.needsSync).toBe(false);
    expect(r3.state).toBe(s2);
    expect(r3.state.items[0]?.done).toBe(1000);
    expect(r3.state.items[0]?.speed).toBe(0);
  });

  it('discards out-of-order seq ticks within the same rev and flags resync on future rev', () => {
    const s = makeState({ rev: 10 });

    const outOfOrder = applyProgressTick(
      s,
      {
        rev: 10,
        seq: 3,
        speed: 80,
        left: 1500,
        oldest_pass_wait_secs: 10,
        items: [{ id: 'p1', done: 500, speed: 80, extract_progress: null }],
        archives: [],
        hosts: [],
      },
      5,
    );
    expect(outOfOrder.applied).toBe(false);
    expect(outOfOrder.needsSync).toBe(false);
    expect(outOfOrder.state).toBe(s);

    const desynced = applyProgressTick(
      s,
      {
        rev: 12,
        seq: 1,
        speed: 80,
        left: 1500,
        oldest_pass_wait_secs: 10,
        items: [{ id: 'p1', done: 500, speed: 80, extract_progress: null }],
        archives: [],
        hosts: [],
      },
      5,
    );
    expect(desynced.applied).toBe(false);
    expect(desynced.needsSync).toBe(true);
    expect(desynced.state).toBe(s);

    // Older state snapshot is also ignored.
    const olderState = makeState({ rev: 9 });
    expect(applyState(s, olderState)).toBe(s);
  });

  it('patches a 10,000-item queue in O(k) while preserving untouched item references', () => {
    const many = Array.from({ length: 10_000 }, (_, i) =>
      item({
        id: `item-${i}`,
        status: i === 5000 ? 'downloading' : 'queued',
        list: 'active',
        size: 1000,
        done: 0,
        speed: 0,
      }),
    );
    const s0 = makeState({ rev: 42, items: many });
    const untouched = s0.items[1234];

    const s1 = applyProgress(s0, {
      rev: 42,
      seq: 1,
      speed: 250,
      left: 9_999_500,
      oldest_pass_wait_secs: 0,
      items: [{ id: 'item-5000', done: 500, speed: 250, extract_progress: null }],
      archives: [],
      hosts: [],
    });

    expect(s1.items[5000]?.done).toBe(500);
    expect(s1.items[1234]).toBe(untouched);
    expect(s1.counts.left).toBe(9_999_500);
  });
});
