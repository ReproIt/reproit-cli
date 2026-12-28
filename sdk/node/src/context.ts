import { AsyncLocalStorage, AsyncResource } from 'node:async_hooks';
import nodeCrypto from 'node:crypto';
import type http from 'node:http';
import dc from 'node:diagnostics_channel';
import { syncBuiltinESMExports } from 'node:module';
import { callerKind, type Caller, type Late } from './caller.ts';
import { type Recording, cutReason, guards, isReservedName, recordAuth,
  recordRead, shared } from './hooks.ts';

const MAX_TICKS = 100_000;
/** Marks a clock tape that has no reads of loggers and drivers. Older captures hold them. */
export const CLOCK_MARKER = 'reproit:clock';
/** Says that `name` made its clock and random reads outside the tape of this capture. */
export const lateMarker = (name: Late): string => `reproit:real-${name}`;
// A larger request is not an ID or a token, and it would make the capture large.
const MAX_RANDOM_BYTES = 4_096;
// The random bytes of one op. The engine refuses a frame over 8 MiB, and hex takes two characters.
const MAX_OP_RANDOM_BYTES = 1024 * 1024;
const HEADER = 'x-reproit-op';
// A host, or a bracketed IPv6 address, with an optional port.
const HOST_ENTRY = /^(\[[0-9a-f:.]+\]|[^:[\]]+)(?::(\d{1,5}))?$/;

export interface Ticks {
  clock?: number[];
  rand?: number[];
  uuid?: string[];
  env?: Record<string, string | null>;
  auth?: unknown[];
  values?: Record<string, unknown[]>;
}

/** Per-operation state: what to serve (replay) or what was read (record). */
export interface OpCtx {
  op: string;
  trace: string;
  reason: string | undefined;
  src: Ticks | undefined;
  rec: Required<Ticks>;
  count: number;
  cursor: { clock: number; rand: number; uuid: number; auth: number };
  valueCursor: Map<string, number>;
  /** False in the replay of an older capture, where loggers and drivers took clock ticks. */
  ownClock: boolean;
  /** One generator for each random queue, so that a spent queue does not shift another one. */
  spent: Map<string, () => number>;
  /** Below zero, no more random bytes are recorded, so that no queue gets a gap. */
  randomLeft: number;
  lastClock: number | undefined;
  rng: () => number;
  /** Set only when the engine wants the response. `over` means it passed the size cap. */
  resp: { chunks: Buffer[]; size: number; over: boolean } | undefined;
}

export const als = shared('reproit.als', () => new AsyncLocalStorage<OpCtx>());

// Captured before patching, because the shim itself must always use the real sources.
const realNow = Date.now.bind(Date);
const RealDate = Date;
const realRandom = Math.random;
const realUUID = nodeCrypto.randomUUID;
const realInt = nodeCrypto.randomInt;
const realValues = nodeCrypto.webcrypto.getRandomValues;

export function newCtx(op: string, trace: string, src?: Ticks): OpCtx {
  return {
    op,
    trace,
    reason: undefined,
    src,
    rec: { clock: [], rand: [], uuid: [], env: Object.create(null) as Required<Ticks>['env'], auth: [],
      values: Object.create(null) as Required<Ticks>['values'] },
    count: 0, cursor: { clock: 0, rand: 0, uuid: 0, auth: 0 }, valueCursor: new Map(), lastClock: undefined, rng: seeded(op),
    ownClock: !src?.clock?.length || Object.hasOwn(src.values ?? {}, CLOCK_MARKER),
    spent: new Map(), randomLeft: MAX_OP_RANDOM_BYTES,
    resp: undefined,
  };
}

function seeded(op: string): () => number {
  let h = 2166136261;
  for (const ch of op) h = Math.imul(h ^ (ch.codePointAt(0) ?? 0), 16777619);
  let a = h >>> 0;
  return () => {
    a = (a + 0x6d2b79f5) >>> 0;
    let t = Math.imul(a ^ (a >>> 15), a | 1);
    t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

function uuidFrom(c: OpCtx): string {
  const h = Array.from({ length: 32 }, () => Math.floor(c.rng() * 16).toString(16));
  h[12] = '4';
  h[16] = '89ab'[Math.floor(c.rng() * 4)] ?? '8';
  const s = h.join('');
  return `${s.slice(0, 8)}-${s.slice(8, 12)}-${s.slice(12, 16)}-${s.slice(16, 20)}-${s.slice(20)}`;
}

// Past the engine's limit the capture would be refused, so later values stay unrecorded.
function room(c: OpCtx): boolean {
  return c.count++ < MAX_TICKS - 1; // one is for the clock marker
}
const recording = (c: OpCtx): Recording =>
  ({ auth: c.rec.auth, values: c.rec.values, room: () => room(c) });

function tickClock(c: OpCtx): number {
  if (c.src) {
    c.lastClock = c.src.clock?.[c.cursor.clock++] ?? c.lastClock;
    return c.lastClock ?? realNow();
  }
  const v = realNow();
  if (room(c)) c.rec.clock.push(v);
  return v;
}

/** The time that `caller` gets inside the operation `c`. */
function timeFor(c: OpCtx, caller: Caller): number {
  if (caller === 'app' || (caller === 'real' && !c.ownClock)) return tickClock(c);
  // The tick that this read took at record time goes, so that the reads of the app keep their
  // place. The package still gets the real time, which its timers compare with.
  if (caller !== 'real' && taped(c, caller)) tickClock(c);
  return realNow();
}

/** True in the replay of an older capture, where `name` took clock ticks and random bytes. */
const taped = (c: OpCtx, name: Late): boolean =>
  c.src !== undefined && !Object.hasOwn(c.src.values ?? {}, lateMarker(name));

function clockNow(): number {
  const c = als.getStore();
  return c ? timeFor(c, callerKind()) : realNow();
}

function randomNext(): number {
  const c = als.getStore();
  if (!c) return realRandom();
  if (c.src) return c.src.rand?.[c.cursor.rand++] ?? c.rng();
  const v = realRandom();
  if (room(c)) c.rec.rand.push(v);
  return v;
}

function uuidNext(): `${string}-${string}-${string}-${string}-${string}` {
  const c = als.getStore();
  const v = c?.src ? (c.src.uuid?.[c.cursor.uuid++] ?? uuidFrom(c)) : realUUID();
  if (c && !c.src && room(c)) c.rec.uuid.push(v);
  return v as `${string}-${string}-${string}-${string}-${string}`;
}

const NONE = Symbol('none');
/** The next recorded value of `name` in replay. */
function served(c: OpCtx, name: string): unknown {
  const values = c.src?.values;
  const list = values && Object.hasOwn(values, name) ? values[name] : undefined;
  const at = c.valueCursor.get(name) ?? 0;
  if (!list || at >= list.length) return NONE;
  c.valueCursor.set(name, at + 1);
  return list[at];
}

/** What replay uses when the tape of `name` has no usable entry. */
function spentGenerator(c: OpCtx, name: string): () => number {
  let rng = c.spent.get(name);
  if (!rng) c.spent.set(name, (rng = seeded(`${c.op} ${name}`)));
  return rng;
}

/** Records the random bytes in `view`, or in replay puts the recorded ones there. */
function tapeBytes(c: OpCtx, view: Buffer): void {
  const name = `reproit:random/${view.length}`;
  if (!c.src) {
    c.randomLeft -= view.length;
    if (c.randomLeft >= 0 && room(c)) (c.rec.values[name] ??= []).push(view.toString('hex'));
    return;
  }
  const hex = served(c, name);
  if (typeof hex === 'string' && hex.length === 2 * view.length && /^[0-9a-f]+$/.test(hex)) {
    view.write(hex, 'hex');
    return;
  }
  const rng = spentGenerator(c, name);
  for (let i = 0; i < view.length; i++) view[i] = Math.floor(rng() * 256);
}

/**
 * Takes the place of one `randomInt` in the tape at call time, so that the order is that of the
 * calls. The returned function turns the real number into the one that the app gets.
 */
function intSlot(c: OpCtx, min: number, max: number): (real: number) => number {
  const name = `reproit:random-int/${min}/${max}`;
  if (c.src) {
    const v = served(c, name);
    const ok = Number.isInteger(v) && (v as number) >= min && (v as number) < max;
    const out = ok ? (v as number) : min + Math.floor(spentGenerator(c, name)() * (max - min));
    return () => out;
  }
  if (!room(c)) return (real) => real;
  const list = (c.rec.values[name] ??= []);
  const at = list.push(null) - 1;
  return (real) => {
    list[at] = real;
    return real;
  };
}

const tapes = (c: OpCtx, caller: Caller): boolean =>
  caller === 'app' || (caller !== 'real' && taped(c, caller));

// The real function runs first, so its checks and errors stay, and the app gets its array.
function randomValues(this: unknown, _array: unknown): unknown {
  const out = Reflect.apply(realValues, this, arguments) as NodeJS.TypedArray;
  const c = als.getStore();
  const size = out.byteLength;
  if (c && size > 0 && size <= MAX_RANDOM_BYTES && tapes(c, callerKind())) {
    tapeBytes(c, Buffer.from(out.buffer, out.byteOffset, size));
  }
  return out;
}

function randomInteger(this: unknown, ...args: unknown[]): unknown {
  const call = (a: unknown[]): unknown => Reflect.apply(realInt, this, a);
  const c = als.getStore();
  if (!c || !tapes(c, callerKind())) return call(args);
  // The same test as in Node for `randomInt(max)` and `randomInt(max, callback)`.
  const short = typeof args[1] === 'undefined' || typeof args[1] === 'function';
  const [min, max] = (short ? [0, args[0]] : [args[0], args[1]]) as [number, number];
  const place = short ? 1 : 2;
  const done = args[place];
  if (typeof done !== 'function') {
    const v = call(args) as number; // throws on bad arguments, before the tape is touched
    return intSlot(c, min, max)(v);
  }
  let give = (real: number): number => real;
  // Node can run this callback in the context of another op, which filled its random cache.
  const bound = AsyncResource.bind((err: unknown, v: number) => done(err, give(v)));
  const out = call(args.with(place, bound));
  give = intSlot(c, min, max); // the callback never runs before this line
  return out;
}

/** Reads an environment variable. Inside an operation the value is recorded or replayed. */
export function env(name: string): string | undefined {
  const real = process.env[name];
  const c = als.getStore();
  if (!c) return real;
  if (c.src) {
    const e = c.src.env;
    return e && Object.hasOwn(e, name) ? (e[name] ?? undefined) : real;
  }
  if (!(name in c.rec.env) && room(c)) c.rec.env[name] = real ?? null;
  return real;
}

export const AuthReplayError = shared('reproit.auth-error', () => class AuthReplayError extends Error {});
export type AuthReplayError = InstanceType<typeof AuthReplayError>;

/**
 * Verifies a token. Inside an operation the claims (never the token) are recorded or replayed,
 * and replay never calls `verify`, because the recorded token is long expired. An async `verify`
 * is recorded when it settles. Replay gives the claims themselves, so `await` the result.
 */
export function verifyAuth<T>(token: string, verify: (token: string) => T): T {
  const c = als.getStore();
  if (!c) return verify(token);
  if (!c.src) return recordAuth(recording(c), token, verify);
  const auth = c.src.auth ?? [];
  if (c.cursor.auth >= auth.length) throw new AuthReplayError('no recorded auth verification is left');
  const claims = auth[c.cursor.auth++];
  if (claims === null) throw new AuthReplayError('the recorded auth verification failed');
  return claims as T;
}

/**
 * Reads in-memory state (a cache, a flag map) through `fn`. Inside an operation the result is
 * recorded under `name`, and replay returns the recorded values in order without calling `fn`.
 * When the recorded list is spent or has no such name, `fn` runs, so a fix that adds a read works.
 * A promise is recorded when it resolves. Replay gives the value itself, so `await` the result.
 */
export function recordValue<T>(name: string, fn: () => T): T {
  const c = als.getStore();
  if (!c) return fn();
  if (c.src) {
    const v = isReservedName(name) ? NONE : served(c, name);
    return v === NONE ? fn() : (v as T);
  }
  return recordRead(recording(c), name, fn);
}

/** Tags SQL with the operation ID so the Postgres proxy can attribute the call. */
export function tagSql(sql: string): string {
  const c = als.getStore();
  return c && !sql.startsWith('/*reproit:') ? `/*reproit:${c.op}*/ ${sql}` : sql;
}

/**
 * Marks the current operation as failed, so it is captured also with a 2xx status. The first
 * reason wins. Outside an operation it does nothing.
 */
export function captureNow(reason: string): void {
  const c = als.getStore();
  if (c) c.reason ??= cutReason(reason);
}

export const { assert, unreachable } = guards(captureNow);

interface HostEntry { host: string; port: string | undefined }
let internal: HostEntry[] = [];

function parseHosts(raw: string): HostEntry[] {
  return raw.split(',').flatMap((e) => {
    const m = HOST_ENTRY.exec(e.trim().toLowerCase());
    return m?.[1] ? [{ host: m[1], port: m[2] === undefined ? undefined : String(+m[2]) }] : [];
  });
}

/**
 * The headers for a call to `url`: the op ID always, and the trace headers only when the host is
 * in REPROIT_INTERNAL_HOSTS. Through a plain HTTP proxy the path holds the full target URL.
 */
function outHeaders(c: OpCtx, origin: string, path: string): [string, string][] {
  const out: [string, string][] = [[HEADER, c.op]];
  if (!internal.length) return out;
  try {
    const u = new URL(/^https?:\/\//i.test(path) ? path : `${origin}${path}`);
    const port = u.port || (u.protocol === 'https:' ? '443' : '80');
    const host = u.hostname.toLowerCase();
    if (!internal.some((e) => e.host === host && (e.port ?? port) === port)) return out;
  } catch {
    return out;
  }
  return [...out, ['x-reproit-trace', c.trace], ['x-reproit-parent', c.op]];
}

export function patchGlobals(): void {
  Math.random = randomNext;
  RealDate.now = clockNow;
  // A proxy keeps statics and `instanceof` intact. Only `new Date()` and `Date()` are rerouted.
  globalThis.Date = new Proxy(RealDate, {
    construct: (t, a, nt) => {
      const c = a.length ? undefined : als.getStore();
      return Reflect.construct(t, c ? [timeFor(c, callerKind())] : a, nt);
    },
    apply: (t) => {
      const c = als.getStore();
      // An older capture has no tick for `Date()`, so its replay must not take one.
      if (!c || !c.ownClock || callerKind() !== 'app') return Reflect.apply(t, undefined, []);
      return new RealDate(tickClock(c)).toString();
    },
  });
  nodeCrypto.randomUUID = uuidNext;
  nodeCrypto.randomInt = randomInteger as typeof realInt;
  syncBuiltinESMExports();
  const desc = { value: uuidNext, configurable: true, writable: true };
  Object.defineProperty(globalThis.crypto, 'randomUUID', desc);
  // `getRandomValues` of `node:crypto` calls this method too.
  Object.defineProperty(globalThis.crypto, 'getRandomValues', { ...desc, value: randomValues });
}

/** Tags outbound HTTP before its headers are written, for fetch and for node:http. */
export function hookOutbound(): void {
  internal = parseHosts(process.env['REPROIT_INTERNAL_HOSTS'] ?? '');
  type Undici = { origin: string; path: string; addHeader(k: string, v: string): void };
  dc.subscribe('undici:request:create', (msg) => {
    const c = als.getStore();
    const { request: r } = msg as { request: Undici };
    if (c) for (const [k, v] of outHeaders(c, String(r.origin), r.path)) r.addHeader(k, v);
  });
  dc.subscribe('http.client.request.created', (msg) => {
    const c = als.getStore();
    const req = (msg as { request: http.ClientRequest }).request;
    if (!c || req.headersSent) return;
    const origin = `${req.protocol}//${String(req.getHeader('host'))}`;
    for (const [k, v] of outHeaders(c, origin, req.path)) {
      if (!req.hasHeader(k)) req.setHeader(k, v);
    }
  });
}
