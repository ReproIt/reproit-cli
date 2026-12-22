// In-process capture for Cloudflare Workers and Vercel Edge: no `reproit proxy` sidecar. A failed
// request is redacted, sealed as RPIT1 with `REPROIT_KEY`, and uploaded to Repro It Cloud with
// the same three calls as the CLI. Every error here fails open: live traffic is never affected.
import { MAX_BODY_BYTES, bodyOf } from './capsule.ts';
import { type CaptureOptions, type Seen, beginOp, capture, readConfig } from './capture.ts';
import { isD1, wrapD1 } from './d1.ts';
import { type Op, enter, errorIdentity, getHost, leave, readBody } from './ops.ts';

export { assert, captureNow, recordValue, unreachable, verifyAuth, setHost, type Host } from './ops.ts';
export { initStorage } from './ops.ts';

const UPLOAD_WAIT_MS = 15_000;

export interface EdgeOptions extends CaptureOptions {
  /** D1 bindings to record. Default: every binding that looks like D1. */
  d1?: string[];
  /** Exact paths that are never captured. */
  ignorePaths?: string[];
}
export interface EdgeContext { waitUntil(promise: Promise<unknown>): void }
type Env = Record<string, unknown>;
type Handler<E, C> = (req: Request, env: E, ctx: C) => Response | Promise<Response>;

function wrapEnv<E extends Env>(env: E, names: string[] | undefined): E {
  if (!env || typeof env !== 'object') return env;
  const out: Env = Object.create(env) as Env;
  for (const [k, v] of Object.entries(env)) {
    if ((names ? names.includes(k) : isD1(v)) && isD1(v)) out[k] = wrapD1(k, v);
  }
  return out as E;
}

function copyBody(op: Op, req: Request): Request | undefined {
  if (!req.body) return undefined;
  op.lost = Number(req.headers.get('content-length') ?? '0') > MAX_BODY_BYTES;
  return op.lost ? undefined : req.clone();
}

async function inbound(req: Request, copy: Request | undefined) {
  const url = new URL(req.url);
  const body = copy ? await readBody(copy) : new Uint8Array();
  return body && { request: { method: req.method.toUpperCase(), target: url.pathname + url.search,
    headers: [...req.headers] as [string, string][], body: bodyOf(body) } };
}

/**
 * Wraps a Worker `fetch(request, env, ctx)` handler. A request that ends with status 500 or more,
 * an unhandled exception, or a failed `assert` or `captureNow` is sealed with `env.REPROIT_KEY`
 * and uploaded with `ctx.waitUntil`. The handler's own result or exception is never changed.
 */
export function withEdgeReproit<E extends Env = Env, C extends EdgeContext = EdgeContext>(
  handler: Handler<E, C>, opts: EdgeOptions = {}): Handler<E, C> {
  const seen: Seen = new Map();
  return async (req, env, ctx) => {
    const host = getHost();
    if (host) return handler(req, host.replaying ? wrapEnv(env, opts.d1) : env, ctx);
    let op: Op | undefined;
    let bodyCopy: Request | undefined;
    const config = readConfig(env, opts);
    try {
      if (config && !(opts.ignorePaths ?? []).includes(new URL(req.url).pathname)) {
        op = await beginOp((name) => req.headers.get(name), opts);
        bodyCopy = copyBody(op, req);
      }
    } catch {
      op = undefined;
    }
    if (!op || !config) return handler(req, env, ctx);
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
      const job = capture(op, { config, opts, seen, signal: () => AbortSignal.timeout(UPLOAD_WAIT_MS) },
        { status, error: threw ? errorIdentity(err) : null }, () => inbound(req, bodyCopy));
      try { ctx.waitUntil(job); } catch { void job; }
    }
    if (threw) throw err;
    return res as Response;
  };
}
