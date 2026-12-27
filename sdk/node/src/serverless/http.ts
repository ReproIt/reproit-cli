// Records `node:http` and `node:https` clients (axios, got, the AWS SDK) in process. `fetch` is
// recorded by the edge core.
import dc from 'node:diagnostics_channel';
import type http from 'node:http';
import { type Body, MAX_BODY_BYTES, bodyOf, callUrl } from '../edge/capsule.ts';
import { current, hopFree, internal, slot } from '../edge/ops.ts';
import { shared } from '../hooks.ts';

type Method = (this: unknown, ...args: unknown[]) => unknown;
type Fill = ReturnType<typeof slot>;
interface Sent { fill: Fill; body: Chunks; url: string }

/** Copies of the bytes that pass, up to the body limit. */
class Chunks {
  private parts: Buffer[] = [];
  private size = 0;
  add(chunk: unknown, encoding?: unknown): void {
    const bytes = typeof chunk === 'string' ? Buffer.from(chunk, typeof encoding === 'string' ? encoding as BufferEncoding : 'utf8')
      : chunk instanceof Uint8Array ? Buffer.from(chunk) : undefined;
    this.size += bytes?.length ?? 0;
    if (bytes && this.size <= MAX_BODY_BYTES) this.parts.push(bytes);
  }
  body(): Body | undefined {
    return this.size > MAX_BODY_BYTES ? undefined : bodyOf(Buffer.concat(this.parts));
  }
}

const calls = new WeakMap<http.ClientRequest, Sent>();
const tap = shared('reproit.http', () => ({ installed: false }));

/** Calls `before` with the arguments of each call of `target[name]`. Nested calls count once. */
function watch(target: object, name: string, before: (args: unknown[]) => void): void {
  const t = target as Record<string, Method>;
  const real = t[name]!;
  t[name] = function (this: unknown, ...args: unknown[]) {
    before(args);
    return Reflect.apply(real, this, args);
  };
}

function started(req: http.ClientRequest): void {
  const op = current();
  const url = op && callUrl(`${req.protocol}//${String(req.getHeader('host'))}${req.path}`);
  if (!op || !url) return;
  if (internal(op, url) && !req.headersSent) {
    req.setHeader('x-reproit-trace', op.trace);
    req.setHeader('x-reproit-parent', op.id);
  }
  const sent: Sent = { fill: slot(op), body: new Chunks(), url };
  calls.set(req, sent);
  let ending = false; // `end(chunk)` calls `write` in some versions of Node.
  watch(req, 'write', ([chunk, encoding]) => { if (!ending) sent.body.add(chunk, encoding); });
  watch(req, 'end', ([chunk, encoding]) => { if (!ending) sent.body.add(chunk, encoding); ending = true; });
  req.once('close', () => { if (!calls.has(req)) return; calls.delete(req); sent.fill(); });
}

const pairs = (raw: string[]): [string, string][] =>
  Array.from({ length: raw.length / 2 }, (_, i) => [raw[2 * i]!.toLowerCase(), raw[2 * i + 1]!]);

function answered(req: http.ClientRequest, res: http.IncomingMessage): void {
  const sent = calls.get(req);
  if (!sent) return;
  const got = new Chunks();
  // The parser pushes each chunk, and null at the end, so the app's own reading does not change.
  watch(res, 'push', ([chunk]) => {
    if (chunk !== null) return got.add(chunk);
    calls.delete(req);
    const [body, reply] = [sent.body.body(), got.body()];
    if (!body || !reply) return sent.fill();
    const headers = Object.entries(req.getHeaders()).map(([k, v]): [string, string] => [k, String(v)]);
    sent.fill({
      call: { http: { method: req.method.toUpperCase(), url: sent.url, headers: hopFree(headers), body } },
      reply: { http: { status: res.statusCode ?? 500, headers: hopFree(pairs(res.rawHeaders), ['content-length']), body: reply } },
    });
  });
}

/** Watches the HTTP clients of the process, once. Outside an op nothing is copied. */
export function recordNodeHttp(): void {
  if (tap.installed) return;
  tap.installed = true;
  const safely = (fn: () => void): void => { try { fn(); } catch { const op = current(); if (op) op.lost = true; } };
  dc.subscribe('http.client.request.created', (m) =>
    safely(() => started((m as { request: http.ClientRequest }).request)));
  dc.subscribe('http.client.response.finish', (m) => {
    const { request, response } = m as { request: http.ClientRequest; response: http.IncomingMessage };
    safely(() => answered(request, response));
  });
}
