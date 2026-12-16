import assert from 'node:assert/strict';
import { spawn, spawnSync, type ChildProcess } from 'node:child_process';
import fs from 'node:fs';
import http from 'node:http';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import { test } from 'node:test';
import { xchacha20poly1305 } from '@noble/ciphers/chacha.js';
import pg from 'pg';
import { createClient } from 'redis';

const root = path.resolve(import.meta.dirname, '..');
const repo = path.resolve(root, '../..');
const bin = process.env['REPROIT_BIN'] ?? path.join(repo, 'target/debug/reproit');
const services = path.join(repo, 'scripts/e2e-services.sh');
const sleep = (ms: number): Promise<void> => new Promise((r) => setTimeout(r, ms));
const listen = (s: net.Server): Promise<number> =>
  new Promise((r) => s.listen(0, '127.0.0.1', () => r((s.address() as net.AddressInfo).port)));

async function freePort(): Promise<number> {
  const s = net.createServer();
  const port = await listen(s);
  await new Promise((r) => s.close(r));
  return port;
}

async function waitPort(port: number, app: ChildProcess): Promise<void> {
  for (let i = 0; i < 300 && app.exitCode === null; i++) {
    const up = await new Promise<boolean>((r) => {
      const s = net.connect(port, '127.0.0.1', () => (s.destroy(), r(true)));
      s.on('error', () => r(false));
    });
    if (up) return;
    await sleep(100);
  }
  throw new Error('the app never listened on its port');
}

// The project dir gets its own node_modules: links to ours, plus the built package itself.
function makeProject(dir: string): void {
  const mods = path.join(dir, 'node_modules');
  fs.mkdirSync(path.join(mods, '@reproit'), { recursive: true });
  for (const name of fs.readdirSync(path.join(root, 'node_modules'))) {
    const from = path.join(root, 'node_modules', name);
    if (!name.startsWith('.')) fs.symlinkSync(from, path.join(mods, name));
  }
  fs.symlinkSync(root, path.join(mods, '@reproit/node'));
}

function buildPackage(): void {
  const build = spawnSync('npx', ['tsc', '-p', 'tsconfig.build.json'], { cwd: root, encoding: 'utf8' });
  assert.equal(build.status, 0, build.stdout + build.stderr);
}

test('golden flow: record, replay offline, fix, keep, check', async (t) => {
  const missing = ['postgres', 'redis-server'].filter((c) => spawnSync('which', [c]).status);
  if (missing.length) return t.skip(`${missing.join(', ')} not installed`);
  assert.ok(fs.existsSync(bin), `reproit binary missing at ${bin}: cargo build -p reproit-cli`);
  buildPackage();

  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'reproit-node-'));
  const project = path.join(tmp, 'project');
  makeProject(project);
  const buggy = fs.readFileSync(path.join(root, 'test/fixtures/app.mjs'), 'utf8');
  const fixed = buggy.replace('row.price_cents.toFixed(0)', '(row.price_cents ?? 0).toFixed(0)');
  assert.notEqual(buggy, fixed);
  const appFile = path.join(project, 'app.mjs');
  fs.writeFileSync(appFile, buggy);
  const mock = http.createServer((_q, r) => r.end('{"rate": 1.5}'));
  let proxy: ChildProcess | undefined;
  const run = (args: string[], env: NodeJS.ProcessEnv = process.env) =>
    spawnSync(bin, args, { cwd: project, env, encoding: 'utf8' });
  try {
    const up = spawnSync(services, ['start', path.join(tmp, 'svc')], { encoding: 'utf8' });
    assert.equal(up.status, 0, up.stderr);
    const url = Object.fromEntries(up.stdout.trim().split('\n').map((l) => l.split(/=(.*)/s)));
    const db = new pg.Client({ connectionString: url['DATABASE_URL'] });
    await db.connect();
    await db.query('CREATE TABLE orders (id int primary key, item text not null, price_cents int)');
    await db.query("INSERT INTO orders VALUES (7, 'lamp', NULL), (8, 'desk', 4900)");
    await db.end();
    const redis = await createClient({ url: url['REDIS_URL'] }).connect();
    await redis.set('discount:7', '10');
    await redis.quit();
    const mockUrl = `http://127.0.0.1:${await listen(mock)}`;

    assert.equal(run(['init', '--', 'node', 'app.mjs']).status, 0);
    const cfg = path.join(project, '.reproit/config.toml');
    const addr = /^(control|http|postgres|redis) = "127\.0\.0\.1:\d+"$/gm;
    const toml = fs.readFileSync(cfg, 'utf8').replace(addr, '$1 = "127.0.0.1:0"');
    assert.equal(toml.match(/= "127\.0\.0\.1:0"/g)?.length, 4);
    fs.writeFileSync(cfg, toml);

    const port = await freePort();
    const env = { ...process.env, ...url, MOCK_URL: mockUrl, PORT: String(port) };
    proxy = spawn(bin, ['proxy', '--', 'node', 'app.mjs'], { cwd: project, stdio: 'inherit', env });
    await waitPort(port, proxy);
    assert.equal((await fetch(`http://127.0.0.1:${port}/orders/7`)).status, 500);
    assert.equal((await fetch(`http://127.0.0.1:${port}/orders/8`)).status, 200);
    proxy.kill('SIGTERM');
    await new Promise((r) => proxy?.once('exit', r));
    spawnSync(services, ['stop', path.join(tmp, 'svc')]);
    mock.close();
    mock.closeAllConnections();

    const bugs = JSON.parse(run(['bugs', '--json']).stdout);
    const list: { id: string }[] = bugs.bugs;
    assert.equal(list.length, 1, JSON.stringify(bugs));
    const id = list[0]!.id;
    const { DATABASE_URL, REDIS_URL, ...offline } = process.env;
    const replay = () => JSON.parse(run([id, '--json'], offline).stdout);
    const failing = replay();
    const seen = [failing.result, failing.upstream_sockets, failing.error?.kind];
    assert.deepEqual(seen, ['still_fails', 0, 'TypeError']);
    assert.match(failing.error.message, /toFixed/);
    fs.writeFileSync(appFile, fixed);
    const after = replay();
    assert.equal(after.result, 'fixed', JSON.stringify(after));
    assert.equal(run(['keep', id]).status, 0);
    const pass = run(['check']);
    assert.equal(pass.status, 0, pass.stdout + pass.stderr);
    assert.match(pass.stdout, /PASS/);
    fs.writeFileSync(appFile, buggy);
    const regress = run(['check']);
    assert.equal(regress.status, 1);
    assert.match(regress.stdout, /REGRESSION/);
  } finally {
    if (proxy?.exitCode === null) proxy.kill('SIGKILL');
    mock.close();
    spawnSync(services, ['stop', path.join(tmp, 'svc')]);
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

type Capture = { effects: { call: { postgres?: { steps: { sql: string; execute: boolean }[] } } }[] };
// A sealed capture is `RPIT1`, a 24-byte nonce, then XChaCha20-Poly1305 data. The dev key is hex.
function openCapture(project: string, id: string): Capture {
  const dir = path.join(project, '.reproit');
  const key = Buffer.from(fs.readFileSync(path.join(dir, 'local.key'), 'utf8').trim(), 'hex');
  const sealed = fs.readFileSync(path.join(dir, 'captures', `${id}.cap`));
  const plain = xchacha20poly1305(key, sealed.subarray(5, 29)).decrypt(sealed.subarray(29));
  return JSON.parse(Buffer.from(plain).toString('utf8'));
}

test('concurrent requests: the pg tagger keeps every capture, without it they drop', {
  timeout: 240_000,
}, async (t) => {
  if (['initdb', 'redis-server'].some((c) => spawnSync('which', [c]).status)) return t.skip('no db');
  buildPackage();
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'reproit-pg-'));
  const project = path.join(tmp, 'project');
  makeProject(project);
  fs.copyFileSync(path.join(root, 'test/fixtures/overlap.mjs'), path.join(project, 'app.mjs'));
  const run = (args: string[]) => spawnSync(bin, args, { cwd: project, encoding: 'utf8' });
  // Starts the proxy and the app, sends two requests at once, and returns the ambiguous drops.
  const record = async (extra: NodeJS.ProcessEnv): Promise<number> => {
    const port = await freePort();
    const env = { ...process.env, ...url, ...extra, PORT: String(port) };
    const proxy = spawn(bin, ['proxy', '--', 'node', 'app.mjs'], { cwd: project, env });
    let log = '';
    proxy.stderr.on('data', (d) => (log += d));
    try {
      await waitPort(port, proxy);
      const ask = async (i: number) => (await fetch(`http://127.0.0.1:${port}/o/${i}`)).status;
      assert.deepEqual(await Promise.all([ask(1), ask(2)]), [500, 500]);
      proxy.kill('SIGTERM');
      await new Promise((r) => proxy.once('exit', r));
    } finally {
      if (proxy.exitCode === null) proxy.kill('SIGKILL');
    }
    const stats = log.split('\n').findLast((l) => l.startsWith('{') && l.includes('"record"'));
    return JSON.parse(stats ?? assert.fail(log)).record.dropped_ambiguous;
  };
  let url: Record<string, string> = {};
  try {
    const up = spawnSync(services, ['start', path.join(tmp, 'svc')], { encoding: 'utf8' });
    assert.equal(up.status, 0, up.stderr);
    url = Object.fromEntries(up.stdout.trim().split('\n').map((l) => l.split(/=(.*)/s)));
    assert.equal(run(['init', '--', 'node', 'app.mjs']).status, 0);
    const cfg = path.join(project, '.reproit/config.toml');
    const addr = /^(control|http|postgres|redis) = "127\.0\.0\.1:\d+"$/gm;
    fs.writeFileSync(cfg, fs.readFileSync(cfg, 'utf8').replace(addr, '$1 = "127.0.0.1:0"'));

    assert.equal(await record({ NO_TAG: '1' }), 2, 'without the tagger both requests drop');
    fs.rmSync(path.join(project, '.reproit/captures'), { recursive: true, force: true });
    assert.equal(await record({}), 0, 'with the tagger nothing drops');
    const bugs: { id: string; target: string }[] = JSON.parse(run(['bugs', '--json']).stdout).bugs;
    assert.deepEqual(bugs.map((b) => b.target).sort(), ['/o/1', '/o/2']);
    for (const { id, target } of bugs) {
      const n = target.slice(-1);
      const sql = openCapture(project, id).effects.flatMap((e) => e.call.postgres?.steps ?? []);
      const mine = sql.filter((s) => s.execute && s.sql.includes(`mark${n}`));
      assert.equal(mine.length, 6, `pg, class config, Drizzle, Prisma, cursor, stream: ${n}`);
      assert.ok(!sql.some((s) => s.sql.includes(`mark${3 - Number(n)}`)), 'no foreign query');
    }
  } finally {
    spawnSync(services, ['stop', path.join(tmp, 'svc')]);
    fs.rmSync(tmp, { recursive: true, force: true, maxRetries: 10, retryDelay: 300 });
  }
});

type RecordStats = { dropped_ambiguous: number; captures: number; ambiguous_by_protocol: object };
type RedisCall = { call: { redis?: { args: { text?: string }[] } } };

test('checkouts under health traffic: Redis and Postgres tags keep all 10 captures', {
  timeout: 240_000,
}, async (t) => {
  if (['initdb', 'redis-server'].some((c) => spawnSync('which', [c]).status)) return t.skip('no db');
  buildPackage();
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'reproit-redis-'));
  const project = path.join(tmp, 'project');
  makeProject(project);
  fs.copyFileSync(path.join(root, 'test/fixtures/checkout.mjs'), path.join(project, 'app.mjs'));
  const run = (args: string[]) => spawnSync(bin, args, { cwd: project, encoding: 'utf8' });
  let url: Record<string, string> = {};
  // Health checks every 15 ms, and 10 checkouts in overlapping pairs. Returns the record stats.
  const record = async (extra: NodeJS.ProcessEnv): Promise<RecordStats> => {
    const port = await freePort();
    const env = { ...process.env, ...url, ...extra, PORT: String(port) };
    const proxy = spawn(bin, ['proxy', '--', 'node', 'app.mjs'], { cwd: project, env });
    let log = '';
    proxy.stderr.on('data', (d) => (log += d));
    try {
      await waitPort(port, proxy);
      const get = async (p: string) => (await fetch(`http://127.0.0.1:${port}${p}`)).status;
      let stop = false;
      const health: number[] = [];
      const pinger = (async () => {
        for (; !stop; await sleep(15)) health.push(await get('/health'));
      })();
      const statuses: number[] = [];
      for (let pair = 0; pair < 5; pair++) {
        statuses.push(...(await Promise.all([1, 2].map((i) => get(`/checkout/${2 * pair + i}`)))));
      }
      stop = true;
      await pinger;
      assert.deepEqual(statuses, Array(10).fill(500));
      assert.ok(health.length > 5 && health.every((s) => s === 200), `health ${health}`);
      proxy.kill('SIGTERM');
      await new Promise((r) => proxy.once('exit', r));
    } finally {
      if (proxy.exitCode === null) proxy.kill('SIGKILL');
    }
    const stats = log.split('\n').findLast((l) => l.startsWith('{') && l.includes('"record"'));
    return JSON.parse(stats ?? assert.fail(log)).record;
  };
  try {
    const up = spawnSync(services, ['start', path.join(tmp, 'svc')], { encoding: 'utf8' });
    assert.equal(up.status, 0, up.stderr);
    url = Object.fromEntries(up.stdout.trim().split('\n').map((l) => l.split(/=(.*)/s)));
    assert.equal(run(['init', '--', 'node', 'app.mjs']).status, 0);
    const cfg = path.join(project, '.reproit/config.toml');
    const addr = /^(control|http|postgres|redis) = "127\.0\.0\.1:\d+"$/gm;
    fs.writeFileSync(cfg, fs.readFileSync(cfg, 'utf8').replace(addr, '$1 = "127.0.0.1:0"'));

    const untagged = await record({ NO_REDIS_TAG: '1' });
    t.diagnostic(`without the Redis tagger: ${JSON.stringify(untagged)}`);
    assert.ok(untagged.dropped_ambiguous > 0, 'the negative control drops captures');
    assert.deepEqual(Object.keys(untagged.ambiguous_by_protocol), ['redis']);
    fs.rmSync(path.join(project, '.reproit/captures'), { recursive: true, force: true });
    const tagged = await record({});
    t.diagnostic(`with the Redis tagger: ${JSON.stringify(tagged)}`);
    assert.deepEqual([tagged.dropped_ambiguous, tagged.captures], [0, 10], JSON.stringify(tagged));
    const bugs: { id: string; target: string }[] = JSON.parse(run(['bugs', '--json']).stdout).bugs;
    const want = Array.from({ length: 10 }, (_, i) => `/checkout/${i + 1}`);
    assert.deepEqual(bugs.map((b) => b.target).sort(), want.sort());
    for (const { id, target } of bugs) {
      const n = target.split('/').pop();
      const effects = openCapture(project, id).effects as unknown as RedisCall[];
      const keys = effects.map((e) => e.call.redis?.args[1]?.text).filter((k) => k !== undefined);
      assert.deepEqual(keys.sort(), [`cart:${n}`, `cart:${n}`, `rl:${n}`], `capture of ${target}`);
    }
  } finally {
    spawnSync(services, ['stop', path.join(tmp, 'svc')]);
    fs.rmSync(tmp, { recursive: true, force: true, maxRetries: 10, retryDelay: 300 });
  }
});

// The customer case: an authored Postgres answer must reach node-postgres with real types, so
// `row.amount.toFixed()` works. The app throws unless every value has the expected JS type, so
// `create --success` passes only when the types are right. No database runs: replay answers.
const TYPED_APP = `
import express from 'express';
import pg from 'pg';
import { createClient } from 'redis';
import { expressErrors, expressMiddleware } from '@reproit/node';

const pool = new pg.Pool({ connectionString: process.env.DATABASE_URL, max: 1 });
// RESP2: an authored capture has no recorded HELLO 3 reply, and replay refuses RESP3.
const redis = createClient({ url: process.env.REDIS_URL, RESP: 2 });
await redis.connect();
const kind = (v) => (v === null ? 'null' : typeof v);
const app = express();
app.use(expressMiddleware());
app.get('/invoices/:id', async (req, res) => {
  const text = await pool.query(
    'SELECT id, amount, ratio, big, paid, discount, meta FROM invoices WHERE id = $1',
    [req.params.id]);
  const visits = await redis.incr('visits');
  const row = text.rows[0];
  const got = {
    text: Object.values(row).map(kind), oids: text.fields.map((f) => f.dataTypeID),
    visits: [kind(visits), visits], plan: row.meta.plan,
  };
  const want = {
    text: ['number', 'number', 'number', 'string', 'boolean', 'null', 'object'],
    oids: [23, 23, 701, 20, 16, 23, 3802], visits: ['number', 1], plan: 'pro',
  };
  if (JSON.stringify(got) !== JSON.stringify(want)) throw new Error(JSON.stringify(got));
  res.json({ total: row.amount.toFixed(2), big: row.big });
});
app.use(expressErrors());
app.listen(Number(process.env.PORT), '127.0.0.1');
`;

test('typed answers: node-postgres gets numbers, booleans, null, and jsonb', async () => {
  assert.ok(fs.existsSync(bin), `reproit binary missing at ${bin}: cargo build -p reproit-cli`);
  buildPackage();
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'reproit-typed-'));
  const project = path.join(tmp, 'project');
  makeProject(project);
  fs.writeFileSync(path.join(project, 'app.mjs'), TYPED_APP);
  const run = (args: string[]) => spawnSync(bin, args, { cwd: project, encoding: 'utf8' });
  const columns = ['id', 'amount', 'ratio', 'big', 'paid', 'discount', 'meta'];
  const typed = {
    columns,
    rows: [[7, 2900, 0.25, 5_000_000_000, true, null, { plan: 'pro' }]],
    types: [null, null, null, null, null, 'int4', null],
  };
  try {
    assert.equal(run(['init', '--', 'node', 'app.mjs']).status, 0);
    const cfg = path.join(project, '.reproit/config.toml');
    const addr = /^(control|http|postgres|redis) = "127\.0\.0\.1:\d+"$/gm;
    fs.writeFileSync(cfg, fs.readFileSync(cfg, 'utf8').replace(addr, '$1 = "127.0.0.1:0"'));
    const spec = { request: { method: 'GET', path: '/invoices/7' }, calls: {} as Record<string, unknown> };
    for (let i = 0; i < 10; i++) {
      fs.writeFileSync(path.join(project, 'spec.json'), JSON.stringify(spec));
      const out = run(['create', 'spec.json', '--success', '--json']);
      const reply = JSON.parse(out.stdout || '{}');
      if (reply.result === 'created') {
        assert.deepEqual([reply.kind, reply.replay.result], ['success', 'pass']);
        const keys = Object.keys(spec.calls).map((k) => k.split(':').slice(0, 2).join(':'));
        assert.deepEqual(keys.sort(), ['pg:select', 'redis:incr']);
        return;
      }
      assert.equal(reply.result, 'diverged', out.stdout + out.stderr);
      const key: string = reply.call_key;
      if (key.startsWith('redis:incr:')) {
        assert.equal(reply.snippet[key], 1, 'the INCR template is an integer reply');
        spec.calls[key] = reply.snippet[key];
      } else if (key.startsWith('pg:select:')) {
        spec.calls[key] = typed;
      } else {
        spec.calls[key] = reply.snippet[key];
      }
    }
    assert.fail(`create never passed: ${JSON.stringify(spec)}`);
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});
