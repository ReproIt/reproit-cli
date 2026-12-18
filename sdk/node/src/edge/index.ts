// In-process capture for Cloudflare Workers and Vercel Edge: no `reproit proxy` sidecar. A failed
// request is redacted, sealed as RPIT1 with `REPROIT_KEY`, and uploaded to Repro It Cloud with
// the same three calls as the CLI. Every error here fails open: live traffic is never affected.
import { type Capture, MAX_BODY_BYTES, bodyOf, fromHex, metadata, newCaptureId, randomHex, routeShape, sealCapsule, validCapture } from './capsule.ts';
import { isD1, wrapD1 } from './d1.ts';
import { settledValues } from '../hooks.ts';
import { type Op, enter, errorIdentity, getHost, initStorage, leave, newOp, rawFetch, readBody } from './ops.ts';
import { type RedactOptions, Redactor, maskText } from './redact.ts';

export { assert, captureNow, recordValue, unreachable, verifyAuth, setHost, type Host } from './ops.ts';
export { initStorage } from './ops.ts';

const DEFAULT_CLOUD = 'https://cloud.reproit.com';
const TOKEN = /^[A-Za-z0-9_-]{1,64}$/;
const PENDING_WAIT_MS = 2_000;
const UPLOAD_WAIT_MS = 15_000;
const MAX_SHAPES = 1_000;

export interface EdgeOptions extends RedactOptions {
  /** Names a service in a trace. 1 to 64 UTF-8 bytes, else no capture is made. */
  service?: string;
  /** Base URL of Repro It Cloud. Default: `env.REPROIT_CLOUD_URL`, else cloud.reproit.com. */
  cloudUrl?: string;
  /** D1 bindings to record. Default: every binding that looks like D1. */
  d1?: string[];
  /** One capture per failure shape per window. Default 60, 0 captures every failure. */
  cooldownSecs?: number;
  /** Exact paths that are never captured. */
  ignorePaths?: string[];
  /** Hosts (`host` or `host:port`) of other Repro It services: they get the trace headers. */
  internalHosts?: string[];
}
export interface EdgeContext { waitUntil(promise: Promise<unknown>): void }
type Env = Record<string, unknown>;
type Handler<E, C> = (req: Request, env: E, ctx: C) => Response | Promise<Response>;

const text = (env: Env, name: string): string | undefined => (typeof env[name] === 'string' ? env[name] : undefined);

function wrapEnv<E extends Env>(env: E, names: string[] | undefined): E {
  if (!env || typeof env !== 'object') return env;
  const out: Env = Object.create(env) as Env;
  for (const [k, v] of Object.entries(env)) {
    if ((names ? names.includes(k) : isD1(v)) && isD1(v)) out[k] = wrapD1(k, v);
  }
  return out as E;
}

async function copyBody(req: Request): Promise<Request | undefined> {
  if (!req.body) return undefined;
  const len = Number(req.headers.get('content-length') ?? '0');
  return len > MAX_BODY_BYTES ? undefined : req.clone();
}

async function settle(op: Op): Promise<boolean> {
  const wait = new Promise<void>((r) => setTimeout(r, PENDING_WAIT_MS));
  await Promise.race([Promise.allSettled(op.pending), wait]);
  return op.effects.length === op.effects.filter(Boolean).length;
}

function build(op: Op, req: Request, body: Uint8Array, status: number, err: unknown, threw: boolean, o: EdgeOptions): Capture {
  const url = new URL(req.url);
  const now = Date.now();
  const c: Capture = {
    format: 1, id: newCaptureId(now), recorded_at_ms: now, op_id: op.id, status: 'failed',
    request: { method: req.method.toUpperCase(), target: url.pathname + url.search, headers: [...req.headers], body: bodyOf(body) },
    outcome: { status, error: threw ? errorIdentity(err) : null },
    effects: op.effects as Capture['effects'], boot: [], support: [],
    ticks: { ...op.ticks, values: settledValues(op.ticks.values) }, trace_id: op.trace,
  };
  if (op.reason !== undefined) c.outcome.capture_reason = op.reason;
  if (op.parent !== undefined) c.parent_op_id = op.parent;
  if (o.service) c.service = o.service;
  return c;
}

async function upload(base: string, apiKey: string, c: Capture, sealed: Uint8Array): Promise<void> {
  const api = async (path: string, body: unknown): Promise<Response> =>
    rawFetch(`${base.replace(/\/+$/, '')}${path}`, {
      method: 'POST', body: JSON.stringify(body), signal: AbortSignal.timeout(UPLOAD_WAIT_MS),
      headers: { authorization: `Bearer ${apiKey}`, 'content-type': 'application/json' },
    });
  const first = await api('/v1/captures/upload-url', { id: c.id, size: sealed.length });
  const url = ((await first.json().catch(() => ({}))) as { url?: unknown }).url;
  if (!first.ok || typeof url !== 'string' || !/^https?:\/\//.test(url)) return;
  const put = await rawFetch(url, { method: 'PUT', body: sealed, signal: AbortSignal.timeout(UPLOAD_WAIT_MS) });
  if (put.ok) await api('/v1/captures', metadata(c, maskText));
}

interface Seen { at: Map<string, number> }
const admit = (seen: Seen, c: Capture, secs: number): boolean => {
  if (secs <= 0) return true;
  const { request: r, outcome: o } = c;
  const shape = JSON.stringify([r.method, routeShape(r.target), o.status, o.error?.kind ?? null, o.capture_reason ?? null]);
  const now = Date.now();
  const at = seen.at.get(shape);
  if (at !== undefined && now - at < secs * 1000) return false;
  if (seen.at.size >= MAX_SHAPES) for (const [k, t] of seen.at) if (now - t >= secs * 1000) seen.at.delete(k);
  if (seen.at.size < MAX_SHAPES) seen.at.set(shape, now);
  return true;
};

async function capture(op: Op, req: Request, bodyCopy: Request | undefined, status: number, err: unknown, threw: boolean,
  env: Env, o: EdgeOptions, seen: Seen, key: Uint8Array): Promise<void> {
  if (op.lost || op.ambiguous || !(await settle(op))) return;
  const body = bodyCopy ? await readBody(bodyCopy) : new Uint8Array();
  const apiKey = text(env, 'REPROIT_API_KEY');
  if (!body || !apiKey) return;
  const c = build(op, req, body, status, err, threw, o);
  new Redactor(o).redact(c);
  if (!validCapture(c) || !admit(seen, c, o.cooldownSecs ?? 60)) return;
  const sealed = sealCapsule(key, new TextEncoder().encode(JSON.stringify(c)));
  await upload(o.cloudUrl ?? text(env, 'REPROIT_CLOUD_URL') ?? DEFAULT_CLOUD, apiKey, c, sealed);
}

/**
 * Wraps a Worker `fetch(request, env, ctx)` handler. A request that ends with status 500 or more,
 * an unhandled exception, or a failed `assert` or `captureNow` is sealed with `env.REPROIT_KEY`
 * and uploaded with `ctx.waitUntil`. The handler's own result or exception is never changed.
 */
export function withEdgeReproit<E extends Env = Env, C extends EdgeContext = EdgeContext>(
  handler: Handler<E, C>, opts: EdgeOptions = {}): Handler<E, C> {
  const seen: Seen = { at: new Map() };
  const internalHosts = (opts.internalHosts ?? []).map((h) => h.toLowerCase());
  return async (req, env, ctx) => {
    const host = getHost();
    if (host) return handler(req, host.replaying ? wrapEnv(env, opts.d1) : env, ctx);
    let op: Op | undefined;
    let bodyCopy: Request | undefined;
    const key = fromHex(text(env, 'REPROIT_KEY') ?? '');
    try {
      const path = new URL(req.url).pathname;
      if (key?.length === 32 && !(opts.ignorePaths ?? []).includes(path)) {
        await initStorage();
        const pick = (n: string): string | undefined => { const v = req.headers.get(n); return v && TOKEN.test(v) ? v : undefined; };
        op = newOp(randomHex(8), pick('x-reproit-trace') ?? randomHex(16), pick('x-reproit-parent'), internalHosts);
        bodyCopy = await copyBody(req);
      }
    } catch {
      op = undefined;
    }
    if (!op || !key) return handler(req, env, ctx);
    let res: Response | undefined;
    let err: unknown;
    let threw = false;
    try {
      res = await enter(op, () => handler(req, wrapEnv(env, opts.d1), ctx));
    } catch (e) {
      threw = true;
      err = e;
    } finally {
      leave(op);
    }
    const status = threw ? 500 : res?.status ?? 500;
    if (status >= 500 || threw || op.reason !== undefined) {
      const job = capture(op, req, bodyCopy, status, err, threw, env, opts, seen, key).catch(() => undefined);
      try { ctx.waitUntil(job); } catch { void job; }
    }
    if (threw) throw err;
    return res as Response;
  };
}
