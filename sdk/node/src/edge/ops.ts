// The state of one request on the edge: its ticks, outbound calls, and failure marks. The ops of
// concurrent requests stay apart through AsyncLocalStorage when the runtime has it. Without it
// the ops that overlap are marked ambiguous and never captured, like the proxy does.
import { type Body, type Effect, type Identity, type Ticks, MAX_BODY_BYTES, MAX_TICKS, bodyOf, callUrl, httpKey } from './capsule.ts';

export interface Op {
  id: string;
  trace: string;
  parent: string | undefined;
  ticks: Ticks;
  count: number;
  reason: string | undefined;
  effects: (Effect | undefined)[];
  pending: Promise<void>[];
  /** Set when something replay needs was not recorded, so the capture would not replay. */
  lost: boolean;
  /** Set when requests overlapped and no isolation exists, so the ticks may be mixed. */
  ambiguous: boolean;
  internalHosts: string[];
}

interface Storage { isolates: boolean; run<T>(op: Op, fn: () => T): T; get(): Op | undefined }

/** What the Node replay runner supplies so that the app's hooks read the recorded ticks. */
export interface Host {
  replaying: boolean;
  recordValue<T>(name: string, fn: () => T): T;
  verifyAuth<T>(token: string, verify: (token: string) => T): T;
  captureNow(reason: string): void;
}
let host: Host | undefined;
export const setHost = (h: Host | undefined): void => { host = h; };
export const getHost = (): Host | undefined => host;

export function newOp(id: string, trace: string, parent: string | undefined, internalHosts: string[]): Op {
  const ticks: Ticks = { clock: [], rand: [], uuid: [], env: {}, auth: [], values: Object.create(null) as Ticks['values'] };
  return { id, trace, parent, ticks, count: 0, reason: undefined, effects: [], pending: [], lost: false, ambiguous: false, internalHosts };
}

const realNow = Date.now.bind(Date);
const RealDate = Date;
const realRandom = Math.random;
const realFetch = globalThis.fetch.bind(globalThis);
const realUUID = globalThis.crypto?.randomUUID?.bind(globalThis.crypto);
/** The unpatched `fetch`, for the upload and for anything that must not be recorded. */
export const rawFetch = realFetch;

let storage: Storage | undefined;
const live = new Set<Op>();

async function makeStorage(none: boolean): Promise<Storage> {
  type Als = new () => { run<T>(s: Op, f: () => T): T; getStore(): Op | undefined };
  let Cls = none ? undefined : (globalThis as { AsyncLocalStorage?: Als }).AsyncLocalStorage;
  if (!Cls && !none) {
    try {
      // A variable specifier keeps bundlers from resolving it where the runtime has no such module.
      const name = 'node:async_hooks';
      Cls = ((await import(/* @vite-ignore */ name)) as { AsyncLocalStorage: Als }).AsyncLocalStorage;
    } catch {
      Cls = undefined;
    }
  }
  if (Cls) {
    const als = new Cls();
    return { isolates: true, run: (op, fn) => als.run(op, fn), get: () => als.getStore() };
  }
  let cur: Op | undefined;
  return { isolates: false, run: (op, fn) => { cur = op; return fn(); }, get: () => (cur && live.has(cur) ? cur : undefined) };
}

/** Picks the isolation once. `none` forces the fallback, which tests use. */
export async function initStorage(force?: 'none'): Promise<void> {
  if (storage && !force) return;
  storage = await makeStorage(force === 'none');
}

const current = (): Op | undefined => storage?.get();
const room = (op: Op): boolean => {
  const ok = op.count++ < MAX_TICKS;
  if (!ok) op.lost = true;
  return ok;
};

const clockNow = (): number => {
  const op = current();
  const v = realNow();
  if (op && room(op)) op.ticks.clock.push(v);
  return v;
};
const randomNext = (): number => {
  const op = current();
  const v = realRandom();
  if (op && room(op)) op.ticks.rand.push(v);
  return v;
};
const uuidNext = (): `${string}-${string}-${string}-${string}-${string}` => {
  const v = (realUUID ?? crypto.randomUUID.bind(crypto))();
  const op = current();
  if (op && room(op)) op.ticks.uuid.push(v);
  return v;
};

const HOP = new Set(['connection', 'keep-alive', 'proxy-authenticate', 'proxy-authorization', 'te',
  'trailer', 'transfer-encoding', 'upgrade', 'proxy-connection']);
const hopFree = (h: Headers, extra: string[] = []): [string, string][] =>
  [...h].filter(([k]) => !HOP.has(k) && !extra.includes(k) && !k.startsWith('x-reproit-'));

async function readBounded(res: { body: ReadableStream<Uint8Array> | null }): Promise<Uint8Array | undefined> {
  const parts: Uint8Array[] = [];
  let size = 0;
  const reader = res.body?.getReader();
  for (let r = await reader?.read(); r && !r.done; r = await reader?.read()) {
    size += r.value.length;
    if (size > MAX_BODY_BYTES) { await reader?.cancel(); return undefined; }
    parts.push(r.value);
  }
  const out = new Uint8Array(size);
  let at = 0;
  for (const p of parts) { out.set(p, at); at += p.length; }
  return out;
}

export const readBody = readBounded;

function internal(op: Op, url: string): boolean {
  const u = new URL(url);
  const port = u.port || (u.protocol === 'https:' ? '443' : '80');
  return op.internalHosts.some((e) => e === u.hostname || e === `${u.hostname}:${port}`);
}

async function recordFetch(op: Op, slot: number, req: Request, copy: Request, res: Response): Promise<void> {
  const url = callUrl(req.url);
  const [reqBytes, resBytes] = await Promise.all([readBounded(copy), readBounded(res)]);
  if (!url || !reqBytes || !resBytes) { op.lost = true; return; }
  const method = req.method.toUpperCase();
  const body: Body = bodyOf(reqBytes);
  op.effects[slot] = {
    key: httpKey(method, url, body),
    call: { http: { method, url, headers: hopFree(req.headers), body } },
    reply: { http: { status: res.status, headers: hopFree(res.headers, ['content-length', 'content-encoding']), body: bodyOf(resBytes) } },
  };
}

async function edgeFetch(input: Request | string | URL, init?: RequestInit): Promise<Response> {
  const op = current();
  if (!op) return realFetch(input, init);
  let req: Request;
  try {
    req = new Request(input instanceof Request ? input.clone() : input, init);
    if (internal(op, req.url)) {
      req.headers.set('x-reproit-trace', op.trace);
      req.headers.set('x-reproit-parent', op.id);
    }
  } catch {
    return realFetch(input, init);
  }
  if (op.effects.length >= 2_000) op.lost = true;
  const copy = req.clone();
  const res = await realFetch(req);
  const slot = op.effects.length;
  op.effects.push(undefined);
  op.pending.push(recordFetch(op, slot, req, copy, res.clone()).catch(() => { op.lost = true; }));
  return res;
}

let depth = 0;
function patch(): void {
  Math.random = randomNext;
  RealDate.now = clockNow;
  // A proxy keeps `Date()`, statics, and `instanceof`: only `new Date()` is rerouted.
  globalThis.Date = new Proxy(RealDate, {
    construct: (t, a, nt) => Reflect.construct(t, a.length || !current() ? a : [clockNow()], nt),
  });
  globalThis.fetch = edgeFetch;
  try { Object.defineProperty(globalThis.crypto, 'randomUUID', { value: uuidNext, configurable: true, writable: true }); } catch { /* read-only here */ }
}
function restore(): void {
  Math.random = realRandom;
  RealDate.now = realNow;
  globalThis.Date = RealDate;
  globalThis.fetch = realFetch;
  if (realUUID) { try { Object.defineProperty(globalThis.crypto, 'randomUUID', { value: realUUID, configurable: true, writable: true }); } catch { /* read-only here */ } }
}

/** Starts the op for the current request and patches the globals while any op is live. */
export function enter<T>(op: Op, fn: () => T): T {
  if (live.size > 0 && !storage?.isolates) {
    op.ambiguous = true;
    for (const o of live) o.ambiguous = true;
  }
  live.add(op);
  if (depth++ === 0) patch();
  return storage?.run(op, fn) ?? fn();
}

export function leave(op: Op): void {
  live.delete(op);
  if (--depth <= 0) { depth = 0; restore(); }
}

const copyJson = (v: unknown): unknown => {
  try { const t = JSON.stringify(v); return t === undefined ? null : JSON.parse(t); } catch { return null; }
};

/** Reads in-memory state through `fn` and records the result under `name`. A promise is
 *  recorded when it resolves, so `await` it. Replay returns the recorded values in order. */
export function recordValue<T>(name: string, fn: () => T): T {
  if (host) return host.recordValue(name, fn);
  const op = current();
  const v = fn();
  if (!op) return v;
  const push = (x: unknown): void => { if (room(op)) (op.ticks.values[name] ??= []).push(copyJson(x)); };
  if (v instanceof Promise) return v.then((x) => { push(x); return x; }) as T;
  push(v);
  return v;
}

/** Verifies a token. The claims, never the token, are recorded and replayed. Use `await` when
 *  `verify` is async: the replay answers at once. */
export function verifyAuth<T>(token: string, verify: (token: string) => T): T {
  if (host) return host.verifyAuth(token, verify);
  const op = current();
  if (!op) return verify(token);
  const push = (x: unknown): void => { if (room(op)) op.ticks.auth.push(x); };
  let out: T;
  try { out = verify(token); } catch (e) { push(null); throw e; }
  if (out instanceof Promise) return out.then((x) => { push(x); return x; }, (e: unknown) => { push(null); throw e; }) as T;
  push(out);
  return out;
}

/** Marks the request as failed so it is captured also with a 2xx status. First reason wins. */
export function captureNow(reason: string): void {
  if (host) return host.captureNow(reason);
  const op = current();
  if (op && op.reason === undefined) op.reason = Array.from(String(reason).slice(0, 2_000)).slice(0, 1_000).join('');
}
export const assert = (condition: unknown, reason: string): void => { if (!condition) captureNow(reason); };
export const unreachable = (reason: string): void => captureNow(reason);

export function errorIdentity(err: unknown): Identity {
  if (!(err instanceof Error)) return { kind: typeof err, message: String(err), frame: null };
  const frame = (err.stack ?? '').split('\n').slice(1).map((l) => /\(?([^()\s]+):(\d+):\d+\)?\s*$/.exec(l))
    .find((m) => m?.[1] && !/node_modules|^node:|@reproit/.test(m[1]));
  return { kind: err.constructor.name || err.name, message: err.message, frame: frame ? `${frame[1]?.split('/').pop()}:${frame[2]}` : null };
}
