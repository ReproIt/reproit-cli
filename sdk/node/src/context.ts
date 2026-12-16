import { AsyncLocalStorage } from 'node:async_hooks';
import nodeCrypto from 'node:crypto';
import type http from 'node:http';
import dc from 'node:diagnostics_channel';
import { syncBuiltinESMExports } from 'node:module';

const MAX_TICKS = 100_000;
const MAX_REASON_CHARS = 1_000;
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
  lastClock: number | undefined;
  rng: () => number;
  /** Set only when the engine wants the response. `over` means it passed the size cap. */
  resp: { chunks: Buffer[]; size: number; over: boolean } | undefined;
}

export const als = new AsyncLocalStorage<OpCtx>();

// Captured before patching, because the shim itself must always use the real sources.
const realNow = Date.now.bind(Date);
const RealDate = Date;
const realRandom = Math.random;
const realUUID = nodeCrypto.randomUUID;

export function newCtx(op: string, trace: string, src?: Ticks): OpCtx {
  return {
    op,
    trace,
    reason: undefined,
    src,
    rec: { clock: [], rand: [], uuid: [], env: Object.create(null) as Required<Ticks>['env'], auth: [],
      values: Object.create(null) as Required<Ticks>['values'] },
    count: 0, cursor: { clock: 0, rand: 0, uuid: 0, auth: 0 }, valueCursor: new Map(), lastClock: undefined, rng: seeded(op),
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
  return c.count++ < MAX_TICKS;
}

function clockNow(): number {
  const c = als.getStore();
  if (!c) return realNow();
  if (c.src) {
    c.lastClock = c.src.clock?.[c.cursor.clock++] ?? c.lastClock;
    return c.lastClock ?? realNow();
  }
  const v = realNow();
  if (room(c)) c.rec.clock.push(v);
  return v;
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

export class AuthReplayError extends Error {}

/**
 * Verifies a token. Inside an operation the claims (never the token) are recorded or replayed,
 * and replay never calls `verify`, because the recorded token is long expired.
 */
export function verifyAuth<T>(token: string, verify: (token: string) => T): T {
  const c = als.getStore();
  if (!c) return verify(token);
  if (!c.src) {
    try {
      const claims = verify(token);
      if (room(c)) c.rec.auth.push(claims);
      return claims;
    } catch (e) {
      if (room(c)) c.rec.auth.push(null);
      throw e;
    }
  }
  const auth = c.src.auth ?? [];
  if (c.cursor.auth >= auth.length) throw new AuthReplayError('no recorded auth verification is left');
  const claims = auth[c.cursor.auth++];
  if (claims === null) throw new AuthReplayError('the recorded auth verification failed');
  return claims as T;
}

const MAX_VALUE_NAME_BYTES = 256;

// The engine refuses a capture with a bad name, so such a read is never recorded.
function validValueName(name: string): boolean {
  return name !== '' && Buffer.byteLength(name) <= MAX_VALUE_NAME_BYTES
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

/**
 * Reads in-memory state (a cache, a flag map) through `fn`. Inside an operation the result is
 * recorded under `name`, and replay returns the recorded values in order without calling `fn`.
 * When the recorded list is spent or has no such name, `fn` runs, so a fix that adds a read works.
 */
export function recordValue<T>(name: string, fn: () => T): T {
  const c = als.getStore();
  if (!c) return fn();
  if (c.src) {
    const list = c.src.values && Object.hasOwn(c.src.values, name) ? c.src.values[name] : undefined;
    const at = c.valueCursor.get(name) ?? 0;
    if (!list || at >= list.length) return fn();
    c.valueCursor.set(name, at + 1);
    return list[at] as T;
  }
  const v = fn();
  if (validValueName(name) && room(c)) (c.rec.values[name] ??= []).push(jsonCopy(v));
  return v;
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
  if (!c || c.reason !== undefined) return;
  const head = String(reason).slice(0, 2 * MAX_REASON_CHARS);
  c.reason = Array.from(head).slice(0, MAX_REASON_CHARS).join('');
}

/** A production-safe assertion: a falsy `condition` calls `captureNow(reason)`. It never throws. */
export function assert(condition: unknown, reason: string): void {
  if (!condition) captureNow(reason);
}

/** Marks a code path that must not run: it calls `captureNow(reason)`. It never throws. */
export function unreachable(reason: string): void {
  captureNow(reason);
}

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
  // A proxy keeps `Date()`, statics, and `instanceof` intact. Only `new Date()` is rerouted.
  globalThis.Date = new Proxy(RealDate, {
    construct: (t, a, nt) =>
      Reflect.construct(t, a.length || !als.getStore() ? a : [clockNow()], nt),
  });
  nodeCrypto.randomUUID = uuidNext;
  syncBuiltinESMExports();
  const desc = { value: uuidNext, configurable: true, writable: true };
  Object.defineProperty(globalThis.crypto, 'randomUUID', desc);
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
