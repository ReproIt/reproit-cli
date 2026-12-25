import type { IncomingMessage, ServerResponse } from 'node:http';
import { als } from './context.ts';
import { beforeResponseEnds, begin, caught, collectBody, finish, install, nodeHeaders, NO_REPLAY, nodeStart, tapResponse } from './core.ts';

type Next = (err?: unknown) => void;

async function run(req: IncomingMessage, res: ServerResponse, next: Next): Promise<void> {
  let b: Awaited<ReturnType<typeof begin>> = { kind: 'pass' };
  try {
    b = await begin(nodeStart(req, await collectBody(req)));
  } catch {
    // Fail open: run the handler as if Repro It were absent.
  }
  if (b.kind === 'fail') {
    res.statusCode = 500;
    res.end(NO_REPLAY);
    return;
  }
  if (b.kind === 'pass') return next();
  const ctx = b.ctx;
  beforeResponseEnds(res, () => finish(ctx, res.statusCode, caught.get(req), nodeHeaders(res)));
  if (ctx.resp) tapResponse(ctx, res); // Outside the call above, so it has the last chunk first.
  als.run(ctx, next);
}

/** Express middleware. Mount it first, before body parsers. */
export function expressMiddleware(): (r: IncomingMessage, s: ServerResponse, n: Next) => void {
  if (!install()) return (_req, _res, next) => next();
  return (req, res, next) => void run(req, res, next);
}

/** Express error middleware. Mount it after the routes and before the app's own error handlers: one
 *  that ends the response first leaves `end` without the error identity. */
type ErrorMw = (e: unknown, r: IncomingMessage, s: ServerResponse, n: Next) => void;
export function expressErrors(): ErrorMw {
  return (err, req, _res, next) => {
    caught.set(req, err);
    next(err);
  };
}
