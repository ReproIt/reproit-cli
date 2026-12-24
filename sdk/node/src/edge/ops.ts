// The state of one request on the edge: its ticks, outbound calls, and failure marks. The ops of
// concurrent requests stay apart through AsyncLocalStorage when the runtime has it. Without it
// the ops that overlap are marked ambiguous and never captured, like the proxy does.
import { type Recording, cutReason, guards, recordAuth, recordRead } from '../hooks.ts';
import { type Effect, type Headers as Pairs, type Identity, type Ticks, MAX_BODY_BYTES, MAX_EFFECTS, MAX_TICKS, bodyOf, callUrl } from './capsule.ts';
import { callKey } from './calls.ts';

export interface Op {
  id: string;
  trace: string;
  parent: string | undefined;
  ticks: Ticks;
  count: number;
  reason: string | undefined;
  effects: (Effect | undefined)[];
  /** Replies that replay can give again to any connection, such as a session `SET`. */
  support: Effect[];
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
  return { id, trace, parent, ticks, count: 0, reason: undefined, effects: [], support: [], pending: [], lost: false, ambiguous: false, internalHosts };
}

const realFetch = globalThis.fetch.bind(globalThis);
/** The unpatched `fetch`, for the upload and for anything that must not be recorded. */
export const rawFetch = realFetch;

const warned = new Map<string, number>();
/** One line for each kind of problem in each `everyMs`. It must hold no key, secret, or body. */
export function warn(kind: string, line: string, everyMs = 60_000): void {
  const now = performance.now();
  if (now - (warned.get(kind) ?? -Infinity) < everyMs) return;
  warned.set(kind, now);
  try { console.warn(`reproit: ${line}`); } catch { /* A warning never fails the app. */ }
}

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

/** The op of the running code. */
export const current = (): Op | undefined => storage?.get();
/** The live op with this ID, or without one the only live op. Several make all ambiguous. */
export function attribute(id?: string): Op | undefined {
  if (id !== undefined) return [...live].find((o) => o.id === id);
  if (live.size > 1) for (const o of live) o.ambiguous = true;
  return live.size === 1 ? [...live][0] : undefined;
}
/** Takes the next place in the call order. Fill it with the effect, or with nothing when the
 *  call cannot be recorded, and then the op is lost. */
export function slot(op: Op): (effect?: Pick<Effect, 'call' | 'reply'>) => void {
  if (op.effects.length >= MAX_EFFECTS) { op.lost = true; return () => {}; }
  const at = op.effects.push(undefined) - 1;
  let resolve = (): void => {};
  op.pending.push(new Promise<void>((r) => { resolve = r; }));
  return (effect) => {
    if (effect) op.effects[at] ??= { key: callKey(effect.call), ...effect };
    else op.lost = true;
    resolve();
  };
}
const room = (op: Op): boolean => {
  const ok = op.count++ < MAX_TICKS;
  if (!ok) op.lost = true;
  return ok;
};

const HOP = new Set(['connection', 'keep-alive', 'proxy-authenticate', 'proxy-authorization', 'te',
  'trailer', 'transfer-encoding', 'upgrade', 'proxy-connection']);
export const hopFree = (h: Iterable<[string, string]>, extra: string[] = []): Pairs =>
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

export function internal(op: Op, url: string): boolean {
  const u = new URL(url);
  const port = u.port || (u.protocol === 'https:' ? '443' : '80');
  return op.internalHosts.some((e) => e === u.hostname || e === `${u.hostname}:${port}`);
}

async function recordFetch(fill: ReturnType<typeof slot>, req: Request, copy: Request, res: Response): Promise<void> {
  const url = callUrl(req.url);
  const [reqBytes, resBytes] = await Promise.all([readBounded(copy), readBounded(res)]);
  if (!url || !reqBytes || !resBytes) return fill();
  const method = req.method.toUpperCase();
  fill({
    call: { http: { method, url, headers: hopFree(req.headers), body: bodyOf(reqBytes) } },
    reply: { http: { status: res.status, headers: hopFree(res.headers, ['content-length', 'content-encoding']), body: bodyOf(resBytes) } },
  });
}

async function edgeFetch(op: Op, real: typeof fetch, input: Request | string | URL, init?: RequestInit): Promise<Response> {
  let req: Request;
  try {
    req = new Request(input instanceof Request ? input.clone() : input, init);
    if (internal(op, req.url)) {
      req.headers.set('x-reproit-trace', op.trace);
      req.headers.set('x-reproit-parent', op.id);
    }
  } catch {
    return real(input, init);
  }
  const copy = req.clone();
  const res = await real(req).catch((err: unknown) => {
    // Replay has no reply to give for this call, so the capture would diverge.
    op.lost = true;
    throw err;
  });
  const fill = slot(op);
  recordFetch(fill, req, copy, res.clone()).catch(() => fill());
  return res;
}

let depth = 0;
let generation = 0;
let undo: (() => void)[] = [];

/** Wraps the function that is at `target[name]` now, which can be a patch of the app, such as a
 *  tracer. When the app has patched over the wrapper by the end, that patch stays. */
function wrap<T extends object, K extends keyof T>(target: T, name: K, make: (real: T[K]) => T[K]): void {
  if (typeof target[name] !== 'function') return;
  const before = Object.getOwnPropertyDescriptor(target, name);
  const mine = make(target[name]);
  const flags = { enumerable: before?.enumerable ?? false, configurable: true, writable: true };
  try {
    Object.defineProperty(target, name, { ...flags, value: mine });
  } catch {
    return; // Read-only here.
  }
  undo.push(() => {
    if (target[name] !== mine) return;
    if (before) Object.defineProperty(target, name, before);
    else delete target[name];
  });
}

function patch(): void {
  const mine = ++generation;
  // A patch of the app can hold on to a wrapper of an earlier request, which must not record.
  const op = (): Op | undefined => (depth > 0 && mine === generation ? current() : undefined);
  const tick = <V>(list: (ticks: Ticks) => V[], value: V): V => {
    const o = op();
    if (o && room(o)) list(o.ticks).push(value);
    return value;
  };
  wrap(Math, 'random', (real) => () => tick((t) => t.rand, real()));
  wrap(Date, 'now', (real) => () => tick((t) => t.clock, Reflect.apply(real, Date, [])));
  // A proxy keeps `Date()`, statics, and `instanceof`: only `new Date()` is recorded.
  wrap(globalThis, 'Date', (Real) => new Proxy(Real, {
    construct: (t, a, nt) => {
      const date = Reflect.construct(t, a, nt) as Date;
      if (!a.length && op()) tick((ticks) => ticks.clock, date.getTime());
      return date;
    },
  }));
  wrap(globalThis, 'fetch', (real) => (input: Request | string | URL, init?: RequestInit) => {
    const o = op();
    return o ? edgeFetch(o, real, input, init) : real(input, init);
  });
  if (globalThis.crypto) {
    wrap(globalThis.crypto, 'randomUUID', (real) =>
      () => tick((t) => t.uuid as ReturnType<typeof real>[], Reflect.apply(real, globalThis.crypto, [])));
  }
}
function restore(): void {
  for (const f of undo.reverse()) f();
  undo = [];
}

/** Starts the op for the current request and patches the globals while any op is live. */
export function enter<T>(op: Op, fn: () => T): T {
  if (live.size > 0 && !storage?.isolates) {
    op.ambiguous = true;
    for (const o of live) o.ambiguous = true;
  }
  live.add(op);
  if (depth++ === 0) patch();
  return storage ? storage.run(op, fn) : fn();
}

export function leave(op: Op): void {
  live.delete(op);
  if (--depth <= 0) { depth = 0; restore(); }
}

const recording = (op: Op): Recording => ({ auth: op.ticks.auth, values: op.ticks.values, room: () => room(op) });

/** Reads in-memory state through `fn` and records the result under `name`. A promise is
 *  recorded when it resolves, so `await` it. Replay returns the recorded values in order. */
export function recordValue<T>(name: string, fn: () => T): T {
  if (host) return host.recordValue(name, fn);
  const op = current();
  return op ? recordRead(recording(op), name, fn) : fn();
}

/** Verifies a token. The claims, never the token, are recorded and replayed. Use `await` when
 *  `verify` is async: the replay answers at once. */
export function verifyAuth<T>(token: string, verify: (token: string) => T): T {
  if (host) return host.verifyAuth(token, verify);
  const op = current();
  return op ? recordAuth(recording(op), token, verify) : verify(token);
}

/** Marks the request as failed so it is captured also with a 2xx status. First reason wins. */
export function captureNow(reason: string): void {
  if (host) return host.captureNow(reason);
  const op = current();
  if (op) op.reason ??= cutReason(reason);
}
export const { assert, unreachable } = guards(captureNow);

export function errorIdentity(err: unknown): Identity {
  if (!(err instanceof Error)) return { kind: typeof err, message: String(err), frame: null };
  const frame = (err.stack ?? '').split('\n').slice(1).map((l) => /\(?([^()\s]+):(\d+):\d+\)?\s*$/.exec(l))
    .find((m) => m?.[1] && !/node_modules|^node:|@reproit/.test(m[1]));
  return { kind: err.constructor.name || err.name, message: err.message, frame: frame ? `${frame[1]?.split('/').pop()}:${frame[2]}` : null };
}
