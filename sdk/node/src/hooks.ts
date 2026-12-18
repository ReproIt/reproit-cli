// The record side of the app hooks, shared by the Node shim and the edge recorder. It has no
// imports, so the edge bundle can load it and the Node entry does not load `@noble`.

/** The longest value name the engine accepts, as `MAX_VALUE_NAME_BYTES` in crates/record. */
export const MAX_VALUE_NAME_BYTES = 256;
const MAX_REASON_CHARS = 1_000;
const enc = new TextEncoder();

/** Where one operation records what the app read. `room` is false past the tick limit. */
export interface Recording {
  auth: unknown[];
  values: Record<string, unknown[]>;
  room(): boolean;
}

/** The engine refuses a capture with a bad value name, so such a read is never recorded. */
export function validValueName(name: string): boolean {
  // eslint-disable-next-line no-control-regex
  return name !== '' && enc.encode(name).length <= MAX_VALUE_NAME_BYTES
    && !/[\u0000-\u001f\u007f-\u009f]/.test(name);
}

// A copy through JSON, so that later changes to the result do not change the record.
function jsonCopy(v: unknown): unknown {
  try {
    const text = JSON.stringify(v);
    return text === undefined ? null : JSON.parse(text);
  } catch {
    return null;
  }
}

// A value slot that has not settled, or that failed. A value can be a real null, so null cannot
// mark it.
const PENDING = Symbol('pending');

// Replay serves reads in call order, so a slot is taken at the call and filled when it settles.
// Until then it holds `empty`: null for auth, which replays as a failed check, or PENDING.
function slot(r: Recording, list: () => unknown[], empty: unknown): (x: unknown) => void {
  if (!r.room()) return () => {};
  const l = list();
  const at = l.push(empty) - 1;
  return (x) => { l[at] = x; };
}

/**
 * Calls `verify` and records the claims, never the token. A throw or a rejection records null, so
 * replay fails closed, and the original error goes to the caller. A promise is recorded when it
 * settles, and a sync `verify` stays sync.
 */
export function recordAuth<T>(r: Recording, token: string, verify: (token: string) => T): T {
  const fill = slot(r, () => r.auth, null);
  const out = verify(token);
  if (!(out instanceof Promise)) { fill(out); return out; }
  return out.then((x: unknown) => { fill(x); return x; }) as T;
}

/** Calls `fn` and records a JSON copy of its result, or of the value its promise resolves to. */
export function recordRead<T>(r: Recording, name: string, fn: () => T): T {
  if (!validValueName(name)) return fn();
  const fill = slot(r, () => (r.values[name] ??= []), PENDING);
  const v = fn();
  if (!(v instanceof Promise)) { fill(jsonCopy(v)); return v; }
  return v.then((x: unknown) => { fill(jsonCopy(x)); return x; }) as T;
}

/**
 * A copy of the values to send, each list cut at its first PENDING slot. Replay then runs `fn`
 * live from that read on, so a failed or unsettled read is never replayed as an invented value.
 * A name with no value left is dropped, because the engine refuses an empty list.
 */
export function settledValues(values: Record<string, unknown[]>): Record<string, unknown[]> {
  const out = Object.create(null) as Record<string, unknown[]>;
  for (const [name, list] of Object.entries(values)) {
    const end = list.indexOf(PENDING);
    const kept = list.slice(0, end < 0 ? list.length : end);
    if (kept.length) out[name] = kept;
  }
  return out;
}

/** The first 1,000 code points of a capture reason. */
export const cutReason = (reason: string): string =>
  Array.from(String(reason).slice(0, 2 * MAX_REASON_CHARS)).slice(0, MAX_REASON_CHARS).join('');

/** `assert` and `unreachable` on top of a `captureNow`. Neither one ever throws. */
export const guards = (captureNow: (reason: string) => void) => ({
  /** A production-safe assertion: a falsy `condition` calls `captureNow(reason)`. */
  assert: (condition: unknown, reason: string): void => { if (!condition) captureNow(reason); },
  /** Marks a code path that must not run: it calls `captureNow(reason)`. */
  unreachable: (reason: string): void => captureNow(reason),
});
