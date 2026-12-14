import { useRef, useSyncExternalStore } from 'react';

export function shallowEqual<T>(a: T, b: T): boolean {
  if (Object.is(a, b)) return true;
  if (!a || !b || typeof a !== 'object' || typeof b !== 'object') return false;
  const ka = Object.keys(a);
  const kb = Object.keys(b);
  if (ka.length !== kb.length) return false;
  for (const k of ka) {
    if (!Object.hasOwn(b, k) || !Object.is((a as Record<string, unknown>)[k], (b as Record<string, unknown>)[k])) {
      return false;
    }
  }
  return true;
}

// State kept outside React: `use` is the hook that renders what `read` answers,
// `useSelect` subscribes to a derived slice without re-rendering on unrelated
// fields, and `notify` tells every mounted one that it changed.
export function externalStore<T>(read: () => T) {
  const listeners = new Set<() => void>();
  const subscribe = (listener: () => void) => {
    listeners.add(listener);
    return () => listeners.delete(listener);
  };
  return {
    use: () => useSyncExternalStore(subscribe, read),
    useSelect: <U>(select: (state: T) => U, equal: (a: U, b: U) => boolean = Object.is): U => {
      const last = useRef<{ has: boolean; value: U }>({ has: false, value: undefined as U });
      return useSyncExternalStore(subscribe, () => {
        const next = select(read());
        if (last.current.has && equal(last.current.value, next)) return last.current.value;
        last.current = { has: true, value: next };
        return next;
      });
    },
    notify: () => {
      for (const listener of listeners) listener();
    },
  };
}
