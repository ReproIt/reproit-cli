import assert from 'node:assert/strict';
import fs from 'node:fs';
import http from 'node:http';
import path from 'node:path';
import { after, before, test } from 'node:test';
import { pathToFileURL } from 'node:url';
import pg from 'pg';
import { Redis } from 'ioredis';
import { type Json, fakeCloud, listen } from './fake.ts';
import { type Run, bin, buildPackage, newProject, root, startServices, stopServices } from './project.ts';

// Every capture is sealed in this process by the built package. The real CLI then opens it with
// the key of the project and replays it, after Postgres, Redis, and the HTTP upstream are gone.
const FIX: [string, string] = ['rows[0].price_cents.toFixed(0)', '(rows[0].price_cents ?? 0).toFixed(0)'];
const SECRETS = ['sk_live_lambdaHeader01', 'lambda-cookie-secret-02', 'lambda-body-secret-03', 'lambda-query-secret-01', 'pw4'];
const API_KEY = 'reproit_live_test';
interface Project { dir: string; run: Run; file: string; source: string; fix: [string, string] }

const cloud = await fakeCloud(API_KEY);
const rates = http.createServer((req, res) => {
  req.resume().on('end', () => res.setHeader('content-type', 'application/json').end(req.url === '/audit' ? '{"ok":true}' : '{"rate":1.5}'));
});
const dirs: string[] = [];
// Each entry frees something that would keep the process alive when `before` fails.
const cleanups: (() => unknown)[] = [];
const once = (fn: () => unknown) => { let ran = false; return async () => { if (!ran) { ran = true; await fn(); } }; };
const closeRates = (): void => { rates.close(); rates.closeAllConnections(); };
const captured = new Map<string, [id: string, project: Project]>();
let key = '';

function project(fixture: string, kind: string, entry: string, fix = FIX): Project {
  const source = fs.readFileSync(path.join(root, 'test/fixtures', fixture), 'utf8');
  const { tmp, project: dir, run } = newProject('rp-sls-', fixture, source);
  dirs.push(tmp);
  assert.equal(run(['init', '--', 'node', 'node_modules/@reproit/node/dist/serverless-run.js', kind, entry]).status, 0);
  if (key) fs.writeFileSync(path.join(dir, '.reproit/local.key'), key);
  key = fs.readFileSync(path.join(dir, '.reproit/local.key'), 'utf8');
  return { dir, run, file: path.join(dir, fixture), source, fix };
}

const load = async (p: Project): Promise<Json> => (await import(pathToFileURL(p.file).href)) as Json;

/** Runs `call`, which must store one capture, and gives the capture to `p`. */
async function record(name: string, p: Project, call: () => Promise<unknown>): Promise<void> {
  cloud.blobs.clear();
  await call();
  assert.equal(cloud.blobs.size, 1, `${name}: one capture reached Cloud before the function returned`);
  const [id, blob] = [...cloud.blobs][0]!;
  fs.mkdirSync(path.join(p.dir, '.reproit/captures'), { recursive: true });
  fs.writeFileSync(path.join(p.dir, `.reproit/captures/${id}.cap`), blob);
  captured.set(name, [id, p]);
}

const apiEvent = (id: number): Json => ({
  version: '2.0', routeKey: 'POST /orders', rawPath: '/orders', rawQueryString: 'mode=full',
  cookies: [`sid=${SECRETS[1]}`], isBase64Encoded: false, queryStringParameters: { mode: 'full' },
  headers: { authorization: `Bearer ${SECRETS[0]}`, 'content-type': 'application/json' },
  requestContext: { http: { method: 'POST', path: '/orders' }, authorizer: { jwt: { claims: { sub: 'u1' } } } },
  body: JSON.stringify({ id, token: SECRETS[2] }),
});
const context = { awsRequestId: 'req-1', functionName: 'shop', getRemainingTimeInMillis: () => 30_000 };
const sqsEvent = (ids: number[]): Json => ({
  Records: ids.map((id) => ({ messageId: `m-${id}`, eventSource: 'aws:sqs', body: JSON.stringify({ id, password: SECRETS[4] }) })),
});

/** One request to a Node handler, whose server parses the body first, as Vercel does. */
async function callNode(handler: http.RequestListener, body: Json): Promise<Json> {
  const server = http.createServer((req, res) => {
    const chunks: Buffer[] = [];
    req.on('data', (c: Buffer) => chunks.push(c)).on('end', () => {
      Object.assign(req, { body: JSON.parse(Buffer.concat(chunks).toString()), query: { mode: 'from-route' } });
      const json = (v: unknown): unknown => res.setHeader('content-type', 'application/json').end(JSON.stringify(v));
      Object.assign(res, { status: (n: number) => { res.statusCode = n; return res; }, json });
      handler(req, res);
    });
  });
  const url = `http://127.0.0.1:${await listen(server)}/api/orders`;
  const res = await fetch(url, { method: 'POST', body: JSON.stringify(body), headers: { 'content-type': 'application/json' } });
  const out = { status: res.status, body: await res.json(), stored: cloud.blobs.size };
  server.close();
  return out;
}

before(async () => {
  assert.ok(fs.existsSync(bin), `no reproit binary at ${bin}: run cargo build -p reproit-cli`);
  buildPackage();
  const dir = fs.mkdtempSync('/tmp/rpsls-');
  dirs.push(dir);
  const stop = once(() => stopServices(path.join(dir, 'svc')));
  cleanups.push(stop);
  const urls = startServices(path.join(dir, 'svc'));
  const db = new pg.Client({ connectionString: urls.DATABASE_URL });
  await db.connect();
  await db.query('CREATE TABLE orders (id int primary key, price_cents int)');
  await db.query('INSERT INTO orders VALUES (7, NULL), (8, 4900)');
  await db.end();
  const redis = new Redis(urls.REDIS_URL);
  await redis.mset('discount:7', '10', 'discount:8', '5');
  await redis.hset('tags', { color: 'red' });
  await redis.quit();
  const projects = {
    api: project('lambda.mjs', 'lambda', 'lambda.api'), queue: project('lambda.mjs', 'lambda', 'lambda.queue'),
    node: project('vercel-node.mjs', 'vercel', 'vercel-node.mjs'),
    web: project('vercel-web.mjs', 'vercel', 'vercel-web.mjs', ['prices[id].toFixed(0)', '(prices[id] ?? 0).toFixed(0)']),
  };
  Object.assign(process.env, urls, { RATES_URL: `http://127.0.0.1:${await listen(rates)}`, REPROIT_KEY: key.trim(),
    REPROIT_API_KEY: API_KEY, REPROIT_CLOUD_URL: cloud.url });

  const cold = await load(projects.api);
  const closeCold = once(() => cold['close']());
  cleanups.unshift(closeCold);
  const boom = (id: number) => assert.rejects(cold['api'](apiEvent(id), context) as Promise<unknown>, TypeError);
  await record('lambda, cold', projects.api, () => boom(7));
  for (let i = 0; i < 6; i++) assert.equal((await cold['api'](apiEvent(8), context) as Json)['statusCode'], 200);
  assert.equal(cloud.blobs.size, 1, 'a passing invocation stores nothing');
  await record('lambda, warm', projects.api, () => boom(7));
  await record('lambda, SQS batch', projects.queue, async () => {
    assert.deepEqual(await cold['queue'](sqsEvent([8, 7]), context), { batchItemFailures: [{ itemIdentifier: 'm-7' }] });
  });
  await closeCold();
  const node = await load(projects.node);
  const closeNode = once(() => node['close']());
  cleanups.unshift(closeNode);
  await record('vercel, node', projects.node, async () => {
    const out = await callNode(node['default'], { id: 7 });
    assert.deepEqual([out['status'], out['body'].mode, out['stored']], [500, 'from-route', 1]);
  });
  await closeNode();
  const web = await load(projects.web);
  await record('vercel, web', projects.web, () => assert.rejects(
    web['POST'](new Request('http://shop.local/api/price', { method: 'POST', body: '{"id":7}' })) as Promise<unknown>, TypeError));
  // From here on nothing is left to call.
  await stop();
  closeRates();
});

after(async () => {
  for (const free of cleanups) await free();
  closeRates();
  cloud.close();
  for (const dir of dirs) fs.rmSync(dir, { recursive: true, force: true, maxRetries: 10, retryDelay: 100 });
});

for (const name of ['lambda, cold', 'lambda, warm', 'lambda, SQS batch', 'vercel, node', 'vercel, web']) {
  test(`${name}: the CLI opens the capture, replays it offline, and checks the fix`, () => {
    const [id, p] = captured.get(name)!;
    const env = { ...process.env, DATABASE_URL: undefined, REDIS_URL: undefined, REPROIT_KEY: undefined };
    const replay = (): Json => {
      const out = p.run([id, '--json'], env);
      assert.ok(out.stdout.startsWith('{'), out.stdout + out.stderr);
      return JSON.parse(out.stdout) as Json;
    };
    fs.writeFileSync(p.file, p.source);
    const failing = replay();
    assert.deepEqual([failing['result'], failing['upstream_sockets']], ['still_fails', 0], JSON.stringify(failing));
    const fixed = p.source.replace(...p.fix);
    assert.notEqual(fixed, p.source);
    fs.writeFileSync(p.file, fixed);
    const after = replay();
    assert.deepEqual([after['result'], after['upstream_sockets']], ['fixed', 0], JSON.stringify(after));
    assert.equal(p.run(['keep', id], env).status, 0);
    const check = p.run(['check'], env);
    assert.equal(check.status, 0, check.stdout + check.stderr);
    fs.writeFileSync(p.file, p.source);
    assert.equal(p.run(['check'], env).status, 1, 'the check finds the bug again');
  });
}
