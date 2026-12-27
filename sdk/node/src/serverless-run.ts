#!/usr/bin/env node
// Runs a Lambda handler or a Vercel Function on Node, for `reproit <id>` replay offline:
//   [app] command = ["npx", "reproit-serverless-run", "lambda", "src/app.handler"]
//   [app] command = ["npx", "reproit-serverless-run", "vercel", "api/orders.mjs"]
// The Node shim serves the recorded values, and the replay proxies serve every outbound call.
import fs from 'node:fs';
import http from 'node:http';
import https from 'node:https';
import { syncBuiltinESMExports } from 'node:module';
import path from 'node:path';
import { pathToFileURL } from 'node:url';
import { recordValue } from './context.ts';
import { collectBody } from './core.ts';
import { respond, toRequest } from './edge-run.ts';
import { bodyOf } from './edge/capsule.ts';
import { replayJobs, withReproitJob } from './job.ts';
import { type LambdaEvent, restoredEvent } from './serverless/event.ts';
import { CONTEXT_VALUE, EVENT_VALUE, statusOf } from './serverless/lambda.ts';
import { QUERY_VALUE } from './serverless/vercel.ts';
import { withReproit } from './web.ts';

type Fields = Record<string, unknown>;
type Handler = (...args: unknown[]) => unknown;
const USAGE = 'usage: reproit-serverless-run lambda <file.handler> | vercel <file>';
const EXTENSIONS = ['', '.mjs', '.js', '.cjs', '.mts', '.ts'];
const REMAINING_MS = 30_000;

/** An app agent, such as the one of the AWS SDK, ignores the proxy variables. Without this its
 *  replay would call the real service. */
function sendAgentsToProxy(): void {
  for (const mod of [http, https] as { Agent: typeof http.Agent }[]) {
    mod.Agent = new Proxy(mod.Agent, {
      construct: (cls, [options], target) =>
        Reflect.construct(cls, [{ ...options, proxyEnv: process.env }], target) as object,
    });
  }
  syncBuiltinESMExports();
}

async function load(file: string): Promise<Fields> {
  const found = EXTENSIONS.map((ext) => path.resolve(file + ext)).find((f) => fs.statSync(f, { throwIfNoEntry: false })?.isFile());
  if (!found) throw new Error(`no such module: ${file}`);
  return (await import(pathToFileURL(found).href)) as Fields;
}

function lambdaContext(): Fields {
  const saved = recordValue<Fields>(CONTEXT_VALUE, () => ({ functionName: 'lambda' }));
  return { ...saved, getRemainingTimeInMillis: () => REMAINING_MS, callbackWaitsForEmptyEventLoop: false };
}

/** The HTTP response of a Lambda result, as API Gateway and Function URLs make it. */
function lambdaResponse(result: unknown): Response {
  const r = (typeof result === 'object' && result !== null ? result : {}) as Fields;
  if (!('statusCode' in r)) return Response.json(result ?? null);
  const headers = new Headers();
  const add = (k: string, v: unknown): void => { for (const x of Array.isArray(v) ? v : [v]) headers.append(k, String(x)); };
  for (const [k, v] of Object.entries({ ...r['headers'] as Fields, ...r['multiValueHeaders'] as Fields })) add(k, v);
  if (Array.isArray(r['cookies'])) add('set-cookie', r['cookies']);
  const text = typeof r['body'] === 'string' ? r['body'] : '';
  const status = statusOf(result);
  const empty = status === 204 || status === 304;
  return new Response(empty ? null : r['isBase64Encoded'] === true ? Buffer.from(text, 'base64') : text, { status, headers });
}

async function lambda(spec: string): Promise<http.RequestListener> {
  const dot = spec.lastIndexOf('.');
  const handler = (await load(spec.slice(0, dot)))[spec.slice(dot + 1)] as Handler | undefined;
  if (typeof handler !== 'function') throw new Error(`${spec} is not a function`);
  const job = process.env['REPROIT_REPLAY_JOB'];
  if (job) {
    withReproitJob(job, (event) => handler(event, lambdaContext()));
    await replayJobs();
  }
  const handle = withReproit(async (req: Request) => {
    const saved = recordValue<LambdaEvent | undefined>(EVENT_VALUE, () => undefined);
    if (!saved) throw new Error('reproit: this capture holds no Lambda event');
    const { pathname, search } = new URL(req.url);
    const body = bodyOf(new Uint8Array(await req.arrayBuffer()));
    const event = restoredEvent(saved, { method: req.method, target: pathname + search, headers: [...req.headers], body });
    return lambdaResponse(await handler(event, lambdaContext()));
  });
  return (req, res) => void handle(toRequest(req, res)).then((out) => respond(res, out)).catch((err: unknown) => crash(res, err));
}

function crash(res: http.ServerResponse, err: unknown): void {
  console.error(err);
  if (!res.headersSent) res.writeHead(500);
  res.end();
}

/** The request and response helpers of the Vercel Node.js runtime. */
function addHelpers(req: http.IncomingMessage, res: http.ServerResponse, body: Buffer): void {
  const lazy = (name: string, make: () => unknown): void => {
    let value: { made: unknown } | undefined;
    Object.defineProperty(req, name, { configurable: true, enumerable: true,
      get: () => (value ??= { made: make() }).made, set: (made: unknown) => { value = { made }; } });
  };
  const url = new URL(req.url ?? '/', 'http://localhost');
  lazy('query', () => recordValue(QUERY_VALUE, () => Object.fromEntries(
    [...new Set(url.searchParams.keys())].map((k) => [k, url.searchParams.getAll(k)]).map(([k, v]) => [k, v!.length > 1 ? v : v![0]]))));
  lazy('cookies', () => Object.fromEntries((req.headers.cookie ?? '').split(/; */).filter(Boolean)
    .map((c) => c.split(/=(.*)/s)).map(([k, v]) => [k, decodeURIComponent(v ?? '')])));
  lazy('body', () => {
    const type = (req.headers['content-type'] ?? '').split(';')[0];
    if (!type) return undefined;
    if (type === 'application/json') return body.length ? JSON.parse(body.toString()) as unknown : undefined;
    if (type === 'application/x-www-form-urlencoded') return Object.fromEntries(new URLSearchParams(body.toString()));
    return type === 'text/plain' ? body.toString() : body;
  });
  const json = (value: unknown): unknown => {
    if (!res.hasHeader('content-type')) res.setHeader('content-type', 'application/json; charset=utf-8');
    return res.end(JSON.stringify(value));
  };
  Object.assign(res, {
    status: (code: number) => { res.statusCode = code; return res; },
    json,
    send: (v: unknown) => (typeof v === 'string' || v instanceof Uint8Array ? res.end(v) : json(v)),
    redirect: (code: number | string, to?: string) =>
      res.writeHead(typeof code === 'number' ? code : 307, { location: to ?? String(code) }).end(),
  });
}

async function vercel(file: string): Promise<http.RequestListener> {
  const mod = await load(file);
  const entry = mod['default'];
  const fetchOf = (entry as { fetch?: Handler } | undefined)?.fetch?.bind(entry);
  return (req, res) => {
    const web = fetchOf ?? mod[req.method ?? 'GET'] as Handler | undefined;
    const run = async (): Promise<unknown> => {
      if (web) return respond(res, await web(toRequest(req, res)) as Response);
      if (typeof entry !== 'function') throw new Error(`${file} has no handler for ${String(req.method)}`);
      const read = await collectBody(req);
      const body = typeof read === 'string' ? Buffer.alloc(0) : read;
      // The shim waits for a body that this header announces, and an empty one is read already.
      if (!body.length) delete req.headers['content-length'];
      addHelpers(req, res, body);
      return (entry as Handler)(req, res);
    };
    run().catch((err: unknown) => crash(res, err));
  };
}

export async function main([kind, target]: string[]): Promise<void> {
  if (!target || (kind !== 'lambda' && kind !== 'vercel')) throw new Error(USAGE);
  if (process.env['REPROIT_MODE'] === 'replay') sendAgentsToProxy();
  const listener = await (kind === 'lambda' ? lambda(target) : vercel(target));
  http.createServer(listener).listen(Number(process.env['PORT'] ?? 8787), '127.0.0.1');
}

if (process.argv[1] && fs.realpathSync(process.argv[1]) === fs.realpathSync(new URL(import.meta.url).pathname)) {
  main(process.argv.slice(2)).catch((err: unknown) => { console.error(err); process.exit(1); });
}
