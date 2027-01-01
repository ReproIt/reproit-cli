// The record side of the app hooks, shared by the Node shim and the edge recorder. It has no
// imports, so the edge bundle can load it and the Node entry does not load `@noble`.

/** The longest value name the engine accepts, as `MAX_VALUE_NAME_BYTES` in crates/record. */
export const MAX_VALUE_NAME_BYTES = 256;
/** The status of an op that got no complete answer: no failure and no success to the engine. */
export const CLIENT_GONE = 499;
const MAX_REASON_CHARS = 1_000;
const enc = new TextEncoder();

/**
 * The one value of `name` for all copies of the SDK. A bundler such as Next.js can load it more than
 * once, and the copies must share the current operation and what they did to the globals.
 */
export function shared<T>(name: string, make: () => T): T {
  const all = globalThis as unknown as Record<symbol, T | undefined>;
  return (all[Symbol.for(name)] ??= make());
}

/** Where one operation records what the app read. `room` is false past the tick limit. */
export interface Recording {
  auth: unknown[];
  values: Record<string, unknown[]>;
  room(): boolean;
}

/** `reproit:` names hold what the SDK itself records, so the app can neither write nor read them. */
export const isReservedName = (name: string): boolean =>
  attempt(() => name.startsWith('reproit:'), false);

/** The engine refuses a capture with a bad value name, so such a read is never recorded. */
export function validValueName(name: string): boolean {
  // eslint-disable-next-line no-control-regex
  return attempt(() => name !== '' && enc.encode(name).length <= MAX_VALUE_NAME_BYTES
    && !/[\u0000-\u001f\u007f-\u009f]/.test(name), false);
}

/** The result of `read`, or `otherwise` when it throws. A value of the app can throw from a getter,
 *  a `toJSON`, or a proxy trap, and that must never reach the app. */
export function attempt<T>(read: () => T, otherwise: T): T {
  try {
    return read();
  } catch {
    return otherwise;
  }
}

/** Waits for `work`, but at most `ms`. */
export async function within(work: Promise<unknown>, ms: number): Promise<void> {
  let timer: ReturnType<typeof setTimeout> | undefined;
  await Promise.race([work, new Promise((r) => { timer = setTimeout(r, ms); })]);
  clearTimeout(timer);
}

/** `JSON.stringify` with U+FFFD for each lone surrogate, which the engine refuses in a string. */
export function strictJson(v: unknown): string | undefined {
  const text = JSON.stringify(v) as string | undefined;
  if (!text?.includes('\\ud')) return text;
  return text.replace(/\\(?:ud[89a-f][0-9a-f]{2}|[^])/g, (m) => (m.length > 2 ? '\\ufffd' : m));
}

// The engine refuses a line with more than 127 levels. The frame and the capture add a few.
const MAX_DEPTH = 100;
const isShallow = (v: unknown, left = MAX_DEPTH): boolean =>
  typeof v !== 'object' || v === null
  || (left > 0 && Object.values(v).every((x) => isShallow(x, left - 1)));

// A copy through JSON, so that later changes to the result do not change the record.
function jsonCopy(v: unknown): unknown {
  return attempt(() => {
    const text = strictJson(v);
    const copy: unknown = text === undefined ? null : JSON.parse(text);
    return isShallow(copy) ? copy : null;
  }, null);
}

// A value slot that has not settled, or that failed. A value can be a real null, so null cannot
// mark it. One copy of the SDK can find the mark of another one.
const PENDING = Symbol.for('reproit.pending');

// Replay serves reads in call order, so a slot is taken at the call and filled when it settles.
// Until then it holds `empty`: null for auth, which replays as a failed check, or PENDING.
function slot(r: Recording, list: () => unknown[], empty: unknown): (x: unknown) => void {
  if (!r.room()) return () => {};
  const l = list();
  const at = l.push(empty) - 1;
  return (x) => { l[at] = x; };
}

/**
 * Fills a slot with a copy of what the app got, now or when its promise resolves. The app keeps its
 * own value: the copy of a promise is made on the side, before a later `await` of the app goes on.
 */
function record(out: unknown, fill: (x: unknown) => void): void {
  try {
    const then = (out as { then?: unknown } | null | undefined)?.then;
    if (typeof then !== 'function') return fill(jsonCopy(out));
    // Another thenable, such as a query builder, can start its work in `then`. So nobody calls it
    // here, and the slot stays empty.
    if (!(out instanceof Promise) || then !== Promise.prototype.then) return;
    void out.then((x: unknown) => fill(jsonCopy(x)), () => {});
  } catch {
    fill(null);
  }
}

/**
 * Calls `verify` and records a copy of the claims, never the token. A throw or a rejection records
 * null, so replay fails closed. The caller gets the very result or error of `verify`.
 */
export function recordAuth<T>(r: Recording, token: string, verify: (token: string) => T): T {
  const fill = slot(r, () => r.auth, null);
  const out = verify(token);
  record(out, fill);
  return out;
}

/** Calls `fn` and records a JSON copy of its result, or of the value its promise resolves to. */
export function recordRead<T>(r: Recording, name: string, fn: () => T): T {
  if (isReservedName(name) || !validValueName(name)) return fn();
  const fill = slot(r, () => (r.values[name] ??= []), PENDING);
  const out = fn();
  record(out, fill);
  return out;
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
  Array.from(attempt(() => String(reason), typeof reason).slice(0, 2 * MAX_REASON_CHARS))
    .slice(0, MAX_REASON_CHARS).join('');

export interface Identity { kind: string; message: string; frame: string | null }

/** The identity of what the app threw. An error whose own fields throw still gets one. */
export function identify(err: unknown, frameOf: (stack: string) => string | null): Identity {
  if (!attempt(() => err instanceof Error, false)) {
    return { kind: typeof err, message: attempt(() => String(err), ''), frame: null };
  }
  const e = err as Error;
  const name = attempt<unknown>(() => e.constructor.name, undefined);
  return {
    kind: typeof name === 'string' && name ? name : attempt(() => String(e.name), 'Error'),
    message: attempt(() => String(e.message), ''),
    frame: attempt(() => frameOf(String(e.stack ?? '')), null),
  };
}

/** `assert` and `unreachable` on top of a `captureNow`. Neither one ever throws. */
export const guards = (captureNow: (reason: string) => void) => ({
  /** A production-safe assertion: a falsy `condition` calls `captureNow(reason)`. */
  assert: (condition: unknown, reason: string): void => { if (!condition) captureNow(reason); },
  /** Marks a code path that must not run: it calls `captureNow(reason)`. */
  unreachable: (reason: string): void => captureNow(reason),
});
