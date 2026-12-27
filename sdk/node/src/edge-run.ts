#!/usr/bin/env node
// Runs a Worker module (`export default { fetch }`) on Node, for `reproit <id>` replay offline:
//   [app] command = ["npx", "reproit-edge-run", "worker.mjs", "--d1", "DB"]
// The Node shim serves the recorded ticks, and `fetch` goes through the replay HTTP proxy, so the
// Worker makes no real call. `--d1 NAME` binds a D1 stub that answers only from the recording.
import fs from 'node:fs';
import http from 'node:http';
import path from 'node:path';
import { Readable } from 'node:stream';
import { pathToFileURL } from 'node:url';
import { captureNow, recordValue, verifyAuth } from './context.ts';
import { onClose } from './core.ts';
import { setHost } from './edge/ops.ts';
import { withReproit } from './web.ts';

type Env = Record<string, unknown>;
interface Worker { fetch(req: Request, env: Env, ctx: { waitUntil(p: unknown): void }): Response | Promise<Response> }

/** Gets only the queries that the capture does not hold. Each one goes to the replay HTTP proxy as a
 *  call to a host that cannot exist. So it is a divergence, also when the app catches the error, and
 *  `--answer` can supply its result. */
function d1Stub(binding: string, replaying: boolean): unknown {
  const ask = async (kind: string, query: unknown): Promise<unknown> => {
    if (replaying) {
      const body = JSON.stringify(query, (_k, v: unknown) => (typeof v === 'bigint' ? String(v) : v));
      const res = await fetch(`http://d1.reproit.invalid/${encodeURIComponent(binding)}/${kind}`,
        { method: 'POST', headers: { 'content-type': 'application/json' }, body }).catch(() => undefined);
      if (res?.ok) return JSON.parse((await res.text()) || 'null');
    }
    throw new Error('reproit replay: this D1 query was not recorded');
  };
  const stmt = (sql: string, params: unknown[]): object => {
    const run = (kind: string) => (...a: unknown[]) => ask(kind, { sql, params: [...params, ...a] });
    // `batch` sends `sql` and `params`, because JSON leaves functions out.
    return { sql, params, bind: (...p: unknown[]) => stmt(sql, p), first: run('first'), run: run('run'), all: run('all'), raw: run('raw') };
  };
  return {
    prepare: (sql: string) => stmt(sql, []),
    batch: (list: unknown[]) => ask('batch', list),
    exec: (sql: string) => ask('exec', { sql }),
    dump: () => ask('dump', {}),
  };
}

/** The Web `Request` of a Node request. */
export function toRequest(req: http.IncomingMessage, res: http.ServerResponse): Request {
  const headers = new Headers();
  for (let i = 0; i + 1 < req.rawHeaders.length; i += 2) headers.append(req.rawHeaders[i] ?? '', req.rawHeaders[i + 1] ?? '');
  const method = req.method ?? 'GET';
  const left = new AbortController();
  onClose(res, (cut) => { if (cut) left.abort(); });
  const init: RequestInit & { duplex?: string } = { method, headers, signal: left.signal };
  if (method !== 'GET' && method !== 'HEAD') Object.assign(init, { body: Readable.toWeb(req), duplex: 'half' });
  return new Request(`http://${req.headers.host ?? 'localhost'}${req.url ?? '/'}`, init);
}

export async function respond(res: http.ServerResponse, out: Response): Promise<void> {
  const headers: Record<string, string | string[]> = {};
  out.headers.forEach((v, k) => { if (k !== 'set-cookie') headers[k] = v; });
  const cookies = out.headers.getSetCookie();
  if (cookies.length) headers['set-cookie'] = cookies;
  delete headers['content-encoding'];
  delete headers['content-length'];
  res.writeHead(out.status, headers);
  res.end(Buffer.from(await out.arrayBuffer()));
}

export async function main(argv: string[]): Promise<void> {
  const file = argv[0];
  if (!file) throw new Error('usage: reproit-edge-run <worker module> [--d1 NAME[,NAME]]');
  const d1 = (argv[argv.indexOf('--d1') + 1] ?? '').split(',').filter((n) => n && argv.includes('--d1'));
  const mod = (await import(pathToFileURL(path.resolve(file)).href)) as { default?: Worker } & Partial<Worker>;
  const worker = mod.default ?? (mod as Worker);
  const env: Env = { ...process.env };
  const replaying = process.env['REPROIT_MODE'] === 'replay';
  for (const name of d1) env[name] = d1Stub(name, replaying);
  setHost({ replaying, recordValue, verifyAuth, captureNow });
  const pending = new Set<Promise<unknown>>();
  const ctx = { waitUntil: (p: unknown): void => { const q = Promise.resolve(p).catch(() => {}); pending.add(q); void q.finally(() => pending.delete(q)); } };
  const handle = withReproit((req: Request) => worker.fetch(req, env, ctx));
  const server = http.createServer((req, res) => {
    handle(toRequest(req, res)).then((out) => respond(res, out), (err: unknown) => {
      res.writeHead(500, { 'content-type': 'text/plain' }).end(String(err instanceof Error ? err.stack : err));
    });
  });
  server.listen(Number(process.env['PORT'] ?? 8787), '127.0.0.1');
}

if (process.argv[1] && fs.realpathSync(process.argv[1]) === fs.realpathSync(new URL(import.meta.url).pathname)) {
  main(process.argv.slice(2)).catch((err: unknown) => { console.error(err); process.exit(1); });
}
