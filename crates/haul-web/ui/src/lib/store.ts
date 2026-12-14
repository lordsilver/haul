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
