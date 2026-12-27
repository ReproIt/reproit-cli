import type { IncomingMessage, ServerResponse } from 'node:http';
import type { Capture } from '../edge/capsule.ts';
import { type Body, MAX_BODY_BYTES, bodyOf } from '../edge/capsule.ts';
import { type Seen, beginOp } from '../edge/capture.ts';
import { withEdgeReproit } from '../edge/index.ts';
import { type Op, enter, getHost, leave } from '../edge/ops.ts';
import { CLIENT_GONE } from '../hooks.ts';
import { collectBody, nodeStart, onClose } from '../core.ts';
import { expressErrors, expressMiddleware } from '../express.ts';
import { withReproit } from '../web.ts';
import { DEFAULT_TIMEOUT_SECS, type ServerlessOptions, config, flush, identityOf, isIgnored, within } from './flush.ts';
import { recordNodeHttp } from './http.ts';

type WaitUntil = (work: Promise<unknown>) => void;
type NodeHandler = (req: IncomingMessage, res: ServerResponse) => unknown;
/** Vercel puts the parameters of a dynamic route here, and the replay runner reads them back. */
export const QUERY_VALUE = 'vercel:query';
// Handlers have their own request and response types, such as `VercelRequest`.
type AnyHandler = (...args: any[]) => unknown;

/** `waitUntil` of the current request on Vercel, as `@vercel/functions` finds it. */
function platformWaitUntil(): WaitUntil | undefined {
  const holder = (globalThis as Record<symbol, { get?: () => { waitUntil?: WaitUntil } } | undefined>)[
    Symbol.for('@vercel/request-context')];
  return holder?.get?.()?.waitUntil;
}

/** Hands `work` to the platform, or gives it back so that the response waits for it. */
function afterResponse(work: Promise<void>): Promise<void> | undefined {
  try {
    const waitUntil = platformWaitUntil();
    if (!waitUntil) return work;
    waitUntil(work);
    return undefined;
  } catch {
    return work;
  }
}

/** The body bytes. Vercel reads the stream first and gives the parsed body as `req.body`. */
async function bodyOfRequest(req: IncomingMessage & { body?: unknown }): Promise<Body | undefined> {
  if (!req.readableDidRead) {
    const bytes = await collectBody(req);
    return typeof bytes === 'string' ? undefined : bodyOf(bytes);
  }
  const parsed = req.body;
  if (parsed === undefined || parsed === null) return { text: '' };
  if (parsed instanceof Uint8Array) return parsed.length > MAX_BODY_BYTES ? undefined : bodyOf(parsed);
  if (typeof parsed === 'string') return { text: parsed };
  const form = req.headers['content-type']?.startsWith('application/x-www-form-urlencoded');
  return { text: form ? new URLSearchParams(parsed as Record<string, string>).toString() : JSON.stringify(parsed) };
}

/** Keeps the bytes of `res` in its socket until the result is called. `res` itself ends as usual, so
 *  the app sees `writableEnded` and cannot change what was sent. */
function hold(res: ServerResponse): () => void {
  const { socket } = res;
  if (!socket) return () => {};
  socket.cork();
  // `res.end` uncorks the socket completely.
  socket.uncork = () => {};
  return () => {
    delete (socket as { uncork?: unknown }).uncork;
    while (socket.writableCorked) socket.uncork();
  };
}

function nodeHandler(handler: NodeHandler, opts: ServerlessOptions, seen: Seen): NodeHandler {
  return async (req, res) => {
    const cfg = config(opts);
    let op: Op | undefined;
    let request: Capture['request'] | undefined;
    try {
      const body = cfg && !isIgnored(opts, req.url ?? '/') ? await bodyOfRequest(req) : undefined;
      if (body) {
        recordNodeHttp();
        const { method, target, headers } = nodeStart(req, 'unreadable');
        request = { method: method.toUpperCase(), target, headers, body };
        op = await beginOp((name) => headers.find(([k]) => k === name)?.[1], opts);
        const query = (req as { query?: unknown }).query;
        if (query && typeof query === 'object') op.ticks.values[QUERY_VALUE] = [{ ...query }];
      }
    } catch {
      op = undefined; // Fail open: run the handler as if Repro It were absent.
    }
    if (!op || !cfg || !request) return handler(req, res);
    const [current, from] = [op, request];
    let ended = false;
    let upload: Promise<void> | undefined;
    /** Ends the op once. The result is the upload that the response must wait for. */
    const end = (status: number, error?: { cause: unknown }): Promise<void> | undefined => {
      if (ended) return undefined;
      ended = true;
      leave(current);
      if (status < 500 && current.reason === undefined) return undefined;
      upload = afterResponse(flush(current, cfg, opts, seen,
        { status, error: identityOf(error) }, () => ({ request: from })));
      return upload;
    };
    const send = res.end as (...args: unknown[]) => ServerResponse;
    res.end = ((...args: unknown[]) => {
      const work = end(res.statusCode);
      res.end = send as typeof res.end;
      if (!work) return Reflect.apply(send, res, args);
      // The process can freeze as soon as the response ends, so the upload goes first.
      const release = hold(res);
      void work.finally(release);
      return Reflect.apply(send, res, args);
    }) as typeof res.end;
    try {
      return await enter(op, () => {
        // An early close ends the op here, so it must be live already.
        onClose(res, (cut) => void end(cut ? CLIENT_GONE : res.statusCode));
        return handler(req, res);
      });
    } catch (err) {
      void end(500, { cause: err });
      throw err;
    } finally {
      await upload;
    }
  };
}

type WebHandler = (req: Request, ...rest: unknown[]) => Response | Promise<Response>;

function webHandler(handler: WebHandler, opts: ServerlessOptions): WebHandler {
  type Ctx = { rest: unknown[]; waitUntil: WaitUntil };
  const wrapped = withEdgeReproit<Record<string, unknown>, Ctx>((req, _env, ctx) => handler(req, ...ctx.rest), opts);
  return async (req, ...rest) => {
    recordNodeHttp();
    const { REPROIT_KEY, REPROIT_API_KEY, REPROIT_CLOUD_URL } = process.env;
    let work: Promise<void> | undefined;
    const ctx: Ctx = { rest, waitUntil: (p) => { work = afterResponse(p as Promise<void>); } };
    try {
      return await wrapped(req, { REPROIT_KEY, REPROIT_API_KEY, REPROIT_CLOUD_URL }, ctx);
    } finally {
      if (work) await within(work, (opts.timeoutSecs ?? DEFAULT_TIMEOUT_SECS) * 1000);
    }
  };
}

/** Under `reproit`, local or in replay, the normal shim records and replays the request. */
function forProxy(handler: AnyHandler): { node: NodeHandler; web: WebHandler } {
  const [before, onError] = [expressMiddleware(), expressErrors()];
  const node: NodeHandler = (req, res) => new Promise((resolve, reject) => {
    const run = async (): Promise<unknown> => (handler as NodeHandler)(req, res);
    before(req, res, () => void run().then(resolve, (err: unknown) => onError(err, req, res, reject)));
  });
  return { node, web: withReproit(handler as WebHandler) as WebHandler };
}

/**
 * Wraps a Vercel Function on the Node.js runtime: a Web handler (`(request) => Response`, also a
 * Next.js route handler) or a Node handler (`(req, res) => ...`). A failed request is uploaded
 * through `waitUntil` when Vercel gives one, and otherwise before the response ends.
 */
export function withVercel<H extends AnyHandler>(handler: H, opts: ServerlessOptions = {}): H {
  const recorded = { node: nodeHandler(handler as NodeHandler, opts, new Map()), web: webHandler(handler as WebHandler, opts) };
  const { node, web } = getHost() ? forProxy(handler) : recorded;
  const isNode = (res: unknown): res is ServerResponse =>
    typeof (res as Partial<ServerResponse> | undefined)?.setHeader === 'function';
  return ((first: unknown, ...rest: unknown[]) =>
    isNode(rest[0]) ? node(first as IncomingMessage, rest[0]) : web(first as Request, ...rest)) as unknown as H;
}
