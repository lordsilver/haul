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

// Applies a lightweight 1-second SSE `progress` delta onto `prev`, keeping
// unchanged item/archive/counts object references intact so memoized rows
// skip re-rendering.
export function applyProgress(prev: State, tick: ProgressTick): State {
  const byId = new Map(tick.items.map((p) => [p.id, p]));
  let itemsChanged = false;
  const dirtyArchives = new Set<string>();
  const itemsById = new Map<string, State['items'][number]>();

  const nextItems = prev.items.map((item) => {
    const p = byId.get(item.id);
    if (!p) {
      itemsById.set(item.id, item);
      return item;
    }
    const ext = p.extract_progress ?? null;
    if (item.done === p.done && item.speed === p.speed && item.extract_progress === ext) {
      itemsById.set(item.id, item);
      return item;
    }
    itemsChanged = true;
    if (item.archive) dirtyArchives.add(item.archive);
    const updated = { ...item, done: p.done, speed: p.speed, extract_progress: ext };
    itemsById.set(updated.id, updated);
    return updated;
  });

  const items = itemsChanged ? nextItems : prev.items;

  let archivesChanged = false;
  const nextArchives =
    dirtyArchives.size === 0
      ? prev.archives
      : prev.archives.map((a) => {
          if (!dirtyArchives.has(a.key)) return a;
          let done = 0;
          let speed = 0;
          let sized = true;
          let firstExt: number | null = null;
          for (const [i, id] of a.ids.entries()) {
            const part = itemsById.get(id);
            if (!part) continue;
            if (i === 0) firstExt = part.extract_progress;
            speed += part.speed;
            if (part.status === 'done') {
              done += part.size;
            } else {
              done += part.size > 0 ? Math.min(part.done, part.size) : part.done;
              if (part.size === 0) sized = false;
            }
          }
          const share = sized && a.size > 0 ? done / a.size : a.ids.length > 0 ? a.tally.done / a.ids.length : a.share;
          const extract_progress = a.complete ? firstExt : a.extract_progress;
          if (done === a.done && speed === a.speed && share === a.share && extract_progress === a.extract_progress) {
            return a;
          }
          archivesChanged = true;
          return { ...a, done, speed, share, extract_progress };
        });

  const archives = archivesChanged ? nextArchives : prev.archives;

  let left = prev.counts.left;
  if (itemsChanged) {
    left = 0;
    for (const item of items) {
      if (item.list === 'active') {
        left += Math.max(0, item.size - item.done);
      }
    }
  }
  const oldestWait = tick.oldest_pass_wait_secs;
  const passingChanged = prev.counts.passing.oldest_wait_secs !== oldestWait;
  const counts =
    left !== prev.counts.left || passingChanged
      ? {
          ...prev.counts,
          left,
          passing: passingChanged ? { ...prev.counts.passing, oldest_wait_secs: oldestWait } : prev.counts.passing,
        }
      : prev.counts;

  if (!itemsChanged && !archivesChanged && counts === prev.counts && prev.speed === tick.speed) {
    return prev;
  }
  return {
    ...prev,
    speed: tick.speed,
    items,
    archives,
    counts,
  };
}

export function connect() {
  const events = new EventSource(paths.events);
  let timer: ReturnType<typeof setTimeout> | null = null;
  events.addEventListener('state', (e) => {
    if (timer) clearTimeout(timer);
    timer = null;
    let state: State;
    try {
      state = JSON.parse((e as MessageEvent<string>).data);
    } catch {
      return;
    }
    const prev = live.state;
    if (prev) {
      state.items = sharedBy(prev.items, state.items, (x) => x.id);
      state.archives = sharedBy(prev.archives, state.archives, (x) => x.key);
      state.hosts = sharedBy(prev.hosts, state.hosts, (x) => x.name);
      state.wrappers = sharedBy(prev.wrappers, state.wrappers, (x) => x.id);
      state.wrapper_cards = sharedBy(prev.wrapper_cards, state.wrapper_cards, (x) => x.key);
      if (deepEqual(prev.counts, state.counts)) state.counts = prev.counts;
    }
    // Another version means Haul was updated and restarted under this page,
    // whose code the new one may no longer understand.
    pageVersion ??= state.version;
    set({ state, offline: false, updated: state.version !== pageVersion });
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
    const next = applyProgress(prev, tick);
    if (next !== prev || live.offline) {
      set({ state: next, offline: false });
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
