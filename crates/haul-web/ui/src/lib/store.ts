import type { ProgressTick } from '@/lib/bindings/ProgressTick';
import type { State } from '@/lib/bindings/State';
import { paths } from '@/lib/client';
import { externalStore } from '@/lib/external-store';
import { type ToastKind, toast } from '@/lib/toast';

// What the engine has to tell the person (`notice` events).
type Notice = { title: string; body: string; kind: 'finished' | 'failed' | 'notice' | 'release' };

const TONE: Record<Notice['kind'], ToastKind> = {
  finished: 'success',
  failed: 'error',
  notice: 'info',
  release: 'info',
};

// Structural equality for plain JSON values: short-circuits on the first
// differing field with zero string allocations (replaces double JSON.stringify).
function deepEqual(a: unknown, b: unknown): boolean {
  if (Object.is(a, b)) return true;
  if (typeof a !== 'object' || typeof b !== 'object' || a === null || b === null) return false;
  if (Array.isArray(a)) {
    if (!Array.isArray(b) || a.length !== b.length) return false;
    for (let i = 0; i < a.length; i++) {
      if (!deepEqual(a[i], b[i])) return false;
    }
    return true;
  }
  if (Array.isArray(b)) return false;
  const oa = a as Record<string, unknown>;
  const ob = b as Record<string, unknown>;
  const ka = Object.keys(oa);
  if (ka.length !== Object.keys(ob).length) return false;
  for (const k of ka) {
    if (!Object.hasOwn(ob, k) || !deepEqual(oa[k], ob[k])) return false;
  }
  return true;
}

// Rows that did not change keep the object they had, so memoized rows skip
// rendering. If every row is unchanged and the order/length match, the array
// reference itself is kept too.
function sharedBy<T>(before: T[] | undefined, now: T[], keyOf: (x: T) => string): T[] {
  if (!before) return now;
  const old = new Map(before.map((x) => [keyOf(x), x]));
  let same = before.length === now.length;
  const out = now.map((x, i) => {
    const was = old.get(keyOf(x));
    const kept = was && deepEqual(was, x) ? was : x;
    if (same && kept !== before[i]) same = false;
    return kept;
  });
  return same ? before : out;
}

// Cached key -> array-index lookup maps keyed by array identity so 1-second
// `progress` ticks patch O(k) changed rows instead of scanning the full queue.
const indexCache = new WeakMap<readonly unknown[], Map<string, number>>();

function indexOf<T>(arr: readonly T[], keyOf: (x: T) => string): Map<string, number> {
  let map = indexCache.get(arr);
  if (!map) {
    map = new Map<string, number>();
    for (let i = 0; i < arr.length; i++) {
      const entry = arr[i];
      if (entry !== undefined) map.set(keyOf(entry), i);
    }
    indexCache.set(arr, map);
  }
  return map;
}

// The engine's state as it streams in over /api/events, and how the stream
// stands: lost for a moment (`offline`), or answered by another version of
// Haul than the one that served this page (`updated`).
export type Live = { state: State | null; offline: boolean; updated: boolean };

let live: Live = { state: null, offline: false, updated: false };
const store = externalStore(() => live);
let pageVersion: string | null = null;

function set(next: Partial<Live>) {
  live = { ...live, ...next };
  store.notify();
}

// Merges a full `state` snapshot onto `prev`, discarding snapshots older than
// `prev.rev` and preserving untouched object references for memoized rows.
export function applyState(prev: State | null, state: State): State {
  if (prev) {
    if (state.rev < prev.rev) return prev;
    state.items = sharedBy(prev.items, state.items, (x) => x.id);
    state.archives = sharedBy(prev.archives, state.archives, (x) => x.key);
    state.hosts = sharedBy(prev.hosts, state.hosts, (x) => x.name);
    state.wrappers = sharedBy(prev.wrappers, state.wrappers, (x) => x.id);
    state.wrapper_cards = sharedBy(prev.wrapper_cards, state.wrapper_cards, (x) => x.key);
    if (deepEqual(prev.counts, state.counts)) state.counts = prev.counts;
  }
  return state;
}

export type ProgressResult = {
  state: State;
  applied: boolean;
  needsSync: boolean;
};

// Applies a revisioned 1-second SSE `progress` delta onto `prev` in O(k) time:
// - Discards obsolete ticks (`tick.rev < prev.rev` or `tick.seq <= lastSeq`).
// - Flags `needsSync` if `tick.rev > prev.rev` (missed structural snapshot).
// - Uses engine-derived archive progress, host telemetry, and remaining bytes
//   directly without duplicating calculation logic in TypeScript.
export function applyProgressTick(prev: State, tick: ProgressTick, lastSeq = 0): ProgressResult {
  if (tick.rev < prev.rev) {
    return { state: prev, applied: false, needsSync: false };
  }
  if (tick.rev > prev.rev) {
    return { state: prev, applied: false, needsSync: true };
  }
  if (tick.seq <= lastSeq) {
    return { state: prev, applied: false, needsSync: false };
  }

  let items = prev.items;
  let itemsChanged = false;
  if (tick.items.length > 0 && prev.items.length > 0) {
    const itemIdx = indexOf(prev.items, (x) => x.id);
    let nextItems: State['items'] | null = null;
    for (const p of tick.items) {
      const idx = itemIdx.get(p.id);
      if (idx === undefined) continue;
      const cur = prev.items[idx];
      if (!cur) continue;
      const ext = p.extract_progress ?? null;
      if (cur.done === p.done && cur.speed === p.speed && cur.extract_progress === ext) {
        continue;
      }
      nextItems ??= prev.items.slice();
      nextItems[idx] = { ...cur, done: p.done, speed: p.speed, extract_progress: ext };
      itemsChanged = true;
    }
    if (nextItems) {
      // Carry the same key -> index map onto the shallow-copied array (IDs and
      // positions are invariant within a single `rev`).
      indexCache.set(nextItems, itemIdx);
      items = nextItems;
    }
  }

  let archives = prev.archives;
  let archivesChanged = false;
  if (tick.archives.length > 0 && prev.archives.length > 0) {
    const archiveIdx = indexOf(prev.archives, (x) => x.key);
    let nextArchives: State['archives'] | null = null;
    for (const a of tick.archives) {
      const idx = archiveIdx.get(a.key);
      if (idx === undefined) continue;
      const cur = prev.archives[idx];
      if (!cur) continue;
      const ext = a.extract_progress ?? null;
      if (cur.done === a.done && cur.speed === a.speed && cur.share === a.share && cur.extract_progress === ext) {
        continue;
      }
      nextArchives ??= prev.archives.slice();
      nextArchives[idx] = { ...cur, done: a.done, speed: a.speed, share: a.share, extract_progress: ext };
      archivesChanged = true;
    }
    if (nextArchives) {
      indexCache.set(nextArchives, archiveIdx);
      archives = nextArchives;
    }
  }

  let hosts = prev.hosts;
  let hostsChanged = false;
  if (tick.hosts.length > 0 && prev.hosts && prev.hosts.length > 0) {
    const hostIdx = indexOf(prev.hosts, (x) => x.name);
    let nextHosts: State['hosts'] | null = null;
    for (const h of tick.hosts) {
      const idx = hostIdx.get(h.name);
      if (idx === undefined) continue;
      const cur = prev.hosts[idx];
      if (!cur) continue;
      if (cur.speed === h.speed && cur.bytes === h.bytes) {
        continue;
      }
      nextHosts ??= prev.hosts.slice();
      nextHosts[idx] = { ...cur, speed: h.speed, bytes: h.bytes };
      hostsChanged = true;
    }
    if (nextHosts) {
      indexCache.set(nextHosts, hostIdx);
      hosts = nextHosts;
    }
  }

  const leftChanged = prev.counts.left !== tick.left;
  const passingChanged = prev.counts.passing.oldest_wait_secs !== tick.oldest_pass_wait_secs;
  const counts =
    leftChanged || passingChanged
      ? {
          ...prev.counts,
          left: tick.left,
          passing: passingChanged
            ? { ...prev.counts.passing, oldest_wait_secs: tick.oldest_pass_wait_secs }
            : prev.counts.passing,
        }
      : prev.counts;

  if (!itemsChanged && !archivesChanged && !hostsChanged && counts === prev.counts && prev.speed === tick.speed) {
    return { state: prev, applied: true, needsSync: false };
  }
  return {
    state: {
      ...prev,
      speed: tick.speed,
      items,
      archives,
      hosts,
      counts,
    },
    applied: true,
    needsSync: false,
  };
}

// Convenience wrapper returning the next `State` (or `prev` if discarded/unchanged).
export function applyProgress(prev: State, tick: ProgressTick, lastSeq = 0): State {
  return applyProgressTick(prev, tick, lastSeq).state;
}

export function connect() {
  const events = new EventSource(paths.events);
  let timer: ReturnType<typeof setTimeout> | null = null;
  let lastSeq = 0;
  let syncing = false;

  const commitState = (incoming: State) => {
    const prev = live.state;
    const merged = applyState(prev, incoming);
    if (merged === prev && prev && incoming.rev < prev.rev) return;
    lastSeq = 0;
    // Another version means Haul was updated and restarted under this page,
    // whose code the new one may no longer understand.
    pageVersion ??= merged.version;
    set({ state: merged, offline: false, updated: merged.version !== pageVersion });
  };

  const resync = () => {
    if (syncing) return;
    syncing = true;
    fetch(paths.state)
      .then((res) => (res.ok ? (res.json() as Promise<State>) : null))
      .then((fresh) => {
        if (fresh) commitState(fresh);
      })
      .catch(() => {})
      .finally(() => {
        syncing = false;
      });
  };

  events.addEventListener('state', (e) => {
    if (timer) clearTimeout(timer);
    timer = null;
    let state: State;
    try {
      state = JSON.parse((e as MessageEvent<string>).data);
    } catch {
      return;
    }
    commitState(state);
  });
  events.addEventListener('progress', (e) => {
    if (timer) clearTimeout(timer);
    timer = null;
    const prev = live.state;
    if (!prev) return;
    let tick: ProgressTick;
    try {
      tick = JSON.parse((e as MessageEvent<string>).data);
    } catch {
      return;
    }
    const res = applyProgressTick(prev, tick, lastSeq);
    if (res.needsSync) {
      resync();
      return;
    }
    if (!res.applied) return;
    lastSeq = tick.seq;
    if (res.state !== prev || live.offline) {
      set({ state: res.state, offline: false });
    }
  });
  events.addEventListener('notice', (e) => {
    let n: Notice;
    try {
      n = JSON.parse((e as MessageEvent<string>).data);
    } catch {
      return;
    }
    // The desktop app shows OS notifications while its window is in the
    // background; in standalone web mode, still toast in unfocused tabs.
    if (!live.state?.desktop || document.hasFocus()) {
      toast(n.body ? `${n.title}: ${n.body}` : n.title, TONE[n.kind]);
    }
  });
  events.addEventListener('error', () => {
    timer ??= setTimeout(() => set({ offline: true }), 1500);
    // The browser reconnects by itself, except after an answer that is no
    // event stream (an error page while Haul starts up, say): start over.
    if (events.readyState === EventSource.CLOSED) setTimeout(connect, 3000);
  });
}

export const useLive = store.use;
export const useLiveSelect = store.useSelect;

// The latest state, for event handlers that must not wait for a render.
export const currentState = () => live.state;
