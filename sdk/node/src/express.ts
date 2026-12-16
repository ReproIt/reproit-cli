import type { IncomingMessage, ServerResponse } from 'node:http';
import { als } from './context.ts';
import { begin, caught, collectBody, finish, install, nodeHeaders, nodeStart, tapResponse } from './core.ts';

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
    res.end('reproit: replay ticks unavailable');
    return;
  }
  if (b.kind === 'pass') return next();
  const ctx = b.ctx;
  if (ctx.resp) tapResponse(ctx, res);
  res.once('close', () => finish(ctx, res.statusCode, caught.get(req), nodeHeaders(res)));
  als.run(ctx, next);
}

/** Express middleware. Mount it first, before body parsers. */
export function expressMiddleware(): (r: IncomingMessage, s: ServerResponse, n: Next) => void {
  if (!install()) return (_req, _res, next) => next();
  return (req, res, next) => void run(req, res, next);
}

/** Express error middleware. Mount it last, so `end` carries the error identity. */
type ErrorMw = (e: unknown, r: IncomingMessage, s: ServerResponse, n: Next) => void;
export function expressErrors(): ErrorMw {
  return (err, req, _res, next) => {
    caught.set(req, err);
    next(err);
  };
}
