import { als } from './context.ts';
import { begin, finish, install, MAX_BODY_BYTES, PASS, type Begin, type StartReq } from './core.ts';

const FAILED = { status: 500 };

/** Reads a copy of the body. Returns null when it is over the limit. */
async function readCopy(req: Request): Promise<Buffer | null> {
  if (!req.body) return Buffer.alloc(0);
  const chunks: Uint8Array[] = [];
  let size = 0;
  // Leaving the loop early cancels the copy. The original stream stays intact for the app.
  for await (const chunk of req.clone().body ?? []) {
    size += chunk.length;
    if (size > MAX_BODY_BYTES) return null;
    chunks.push(chunk);
  }
  return Buffer.concat(chunks);
}

async function webStart(req: Request): Promise<StartReq> {
  const { pathname, search } = new URL(req.url);
  const headers = [...req.headers] as [string, string][];
  return { method: req.method, target: pathname + search, headers, body: await readCopy(req) };
}

/**
 * Wraps a Web Standard `Request -> Response` handler. Next.js route handler:
 * `export const POST = withReproit(handler)`. Hono: `serve({ fetch: withReproit(app.fetch) })`.
 * Other arguments, such as a route context, go to the handler unchanged.
 */
export function withReproit<Q extends Request, A extends unknown[]>(
  handler: (req: Q, ...rest: A) => Response | Promise<Response>,
): (req: Q, ...rest: A) => Promise<Response> {
  if (!install()) return async (req, ...rest) => handler(req, ...rest);
  return async (req, ...rest) => {
    let b: Begin = PASS;
    try {
      b = await begin(await webStart(req));
    } catch {
      // Fail open: run the handler as if Repro It were absent.
    }
    if (b.kind === 'fail') return new Response('reproit: replay ticks unavailable', FAILED);
    if (b.kind === 'pass') return handler(req, ...rest);
    const ctx = b.ctx;
    try {
      const res = await als.run(ctx, () => handler(req, ...rest));
      finish(ctx, res.status, undefined);
      return res;
    } catch (err) {
      finish(ctx, 500, err);
      throw err;
    }
  };
}
