import { als, type OpCtx } from './context.ts';
import { attempt } from './hooks.ts';
import { addChunk, begin, caught, finish, finishCut, flushed, install, MAX_BODY_BYTES, NO_REPLAY, PASS, type Begin, type Skip, type StartReq } from './core.ts';

const FAILED = { status: 500 };

/** Reads a copy of the body. Returns the reason when it is over the limit. */
async function readCopy(req: Request): Promise<Buffer | Skip> {
  // The clone tees the body, so the original stream stays intact for the app.
  const reader = req.body ? req.clone().body?.getReader() : undefined;
  if (!reader) return Buffer.alloc(0);
  const chunks: Uint8Array[] = [];
  let size = 0;
  for (let r = await reader.read(); !r.done; r = await reader.read()) {
    size += r.value.length;
    if (size > MAX_BODY_BYTES) {
      // A cancelled tee branch settles only once the other branch is read or cancelled too.
      // The app reads that branch, so awaiting here would hang until the app runs.
      reader.cancel().catch(() => {});
      return 'too_large';
    }
    chunks.push(r.value);
  }
  return Buffer.concat(chunks);
}

/** Copies the response body through a clone, so the app's response is never touched. It rejects when
 *  the body of the app fails. */
async function readResponse(ctx: OpCtx, res: Response): Promise<void> {
  const copy = attempt(() => res.clone(), undefined);
  if (!copy) ctx.resp = undefined; // No `Response`, or one whose body is in use.
  for await (const chunk of copy?.body ?? []) {
    addChunk(ctx, chunk);
    if (ctx.resp?.over) return;
  }
}

async function webStart(req: Request): Promise<StartReq> {
  const { pathname, search } = new URL(req.url);
  const headers = [...req.headers] as [string, string][];
  return { method: req.method, target: pathname + search, headers, body: await readCopy(req) };
}

/**
 * Wraps a Web Standard `Request -> Response` handler. Next.js route handler:
 * `export const POST = withReproit(handler)`. Hono: `serve({ fetch: withReproit(app.fetch) })`,
 * with `honoErrors()` for the errors that Hono answers itself.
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
    if (b.kind === 'fail') return new Response(NO_REPLAY, FAILED);
    if (b.kind === 'pass') return handler(req, ...rest);
    const ctx = b.ctx;
    let open = true;
    const end = (how: () => unknown): void => { if (open) { open = false; how(); } };
    // The framework aborts this signal when the client leaves. A handler that never returns would
    // keep its op open in the engine.
    const gone = (): void => end(() => finishCut(ctx));
    attempt(() => {
      if (req.signal.aborted) gone();
      else req.signal.addEventListener('abort', gone, { once: true });
    }, undefined);
    let res: Response;
    try {
      res = await als.run(ctx, () => handler(req, ...rest));
    } catch (err) {
      end(() => finish(ctx, 500, err));
      await flushed();
      throw err;
    }
    // A handler can return no `Response` at all. The framework then answers 500.
    const done = (): void => end(() => finish(ctx, attempt(() => res.status, 500), caught.get(ctx),
      attempt(() => [...res.headers], [])));
    if (ctx.resp) {
      const read = readResponse(ctx, res).then(done, (err: unknown) => end(() => finishCut(ctx, err)));
      // `end` goes out before the response, or a stop of the app right after it can lose the
      // `end`. A body in memory is read within this turn. A stream is not held back.
      await Promise.race([read, new Promise((r) => setImmediate(r))]);
    } else done();
    await flushed();
    return res;
  };
}
