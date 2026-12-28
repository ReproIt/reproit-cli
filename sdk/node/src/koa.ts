import type { IncomingMessage, ServerResponse } from 'node:http';
import { als } from './context.ts';
import { begin, caught, collectBody, endWithResponse, install, NO_REPLAY, nodeStart, PASS,
  type Begin } from './core.ts';
import { attempt } from './hooks.ts';

/** What the adapter needs from a Koa 2 or Koa 3 context. `koa` is not a dependency. */
interface KoaContext {
  req: IncomingMessage;
  res: ServerResponse;
  originalUrl: string;
  status: number;
  body: unknown;
  app: { emit(event: string, ...args: unknown[]): boolean };
}
type KoaMiddleware = (ctx: KoaContext, next: () => Promise<unknown>) => Promise<unknown>;

const TAPPED = Symbol.for('reproit.koa');
// The codes of a connection that broke, also `HPE_*` for a request cut short. With the client gone,
// they are no error of the app.
const GONE_CODES = new Set(['ECONNRESET', 'EPIPE', 'ECONNABORTED', 'ERR_STREAM_PREMATURE_CLOSE']);

/** Keeps `err` as the error of the request. An error that only says that the client left, or a
 *  4xx after it left, is dropped: it would turn the cut response into a failure. */
function note({ req, res }: KoaContext, err: unknown): void {
  if (err === null || err === undefined) return;
  const { code, status } = err as { code?: string; status?: number };
  const left = res.destroyed || req.socket.destroyed;
  const broken = GONE_CODES.has(code ?? '') || code?.startsWith('HPE_');
  if (left && (broken || (status! >= 400 && status! < 500))) return;
  caught.set(req, err);
}

/**
 * Also sees the errors that only reach the `error` event of the app: from `ctx.onerror`, for
 * example when a body stream fails, and from an error middleware that calls `app.emit`. The event
 * and its listeners stay as they are. An error that a middleware of ours saw first wins, because
 * Koa and error middleware can emit a replacement for it.
 */
function watch(app: KoaContext['app']): void {
  if (Object.hasOwn(app, TAPPED)) return;
  const emit = app.emit;
  app.emit = function (this: unknown, event: string, ...args: unknown[]): boolean {
    const [err, ctx] = args as [unknown, KoaContext | undefined];
    if (event === 'error') attempt(() => { if (ctx && !caught.has(ctx.req)) note(ctx, err); }, undefined);
    return Reflect.apply(emit, this, [event, ...args]) as boolean;
  };
  Object.defineProperty(app, TAPPED, { value: true });
}

/** Runs the later middleware, and keeps what it throws. The same value goes on. */
async function passing(ctx: KoaContext, next: () => Promise<unknown>): Promise<unknown> {
  try {
    return await next();
  } catch (err) {
    attempt(() => note(ctx, err), undefined);
    throw err;
  }
}

/** Koa middleware: `app.use(koaMiddleware())`. Mount it first, before error middleware and body
 *  parsers. Middleware that is added before it runs outside the operation. */
export function koaMiddleware(): KoaMiddleware {
  if (!install()) return (_ctx, next) => next();
  return async (ctx, next) => {
    let b: Begin = PASS;
    try {
      const start = nodeStart(ctx.req, await collectBody(ctx.req));
      // `koa-mount` and rewrites change `req.url`. Replay needs the target that the client sent.
      b = await begin({ ...start, target: ctx.originalUrl });
    } catch {
      // Fail open: run the app as if Repro It were absent.
    }
    if (b.kind === 'fail') {
      ctx.status = 500;
      ctx.body = NO_REPLAY;
      return;
    }
    if (b.kind === 'pass') return next();
    endWithResponse(b.ctx, ctx.req, ctx.res);
    watch(ctx.app);
    return als.run(b.ctx, () => passing(ctx, next));
  };
}

/** Koa middleware for an app whose own error middleware catches errors and does not throw them
 *  again. Mount it directly after that middleware. It keeps the error and throws it again. */
export function koaErrors(): KoaMiddleware {
  return passing;
}
