import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import fs from 'node:fs';
import http from 'node:http';
import net from 'node:net';
import path from 'node:path';
import { test } from 'node:test';
import { xchacha20poly1305 } from '@noble/ciphers/chacha.js';
import pg from 'pg';
import { createClient } from 'redis';
import { listen } from './fake.ts';
import { bin, bugs, buildPackage, initProject, newProject, recordStats, root, runProxy, startServices,
  stopServices } from './project.ts';

const sleep = (ms: number): Promise<void> => new Promise((r) => setTimeout(r, ms));
const fixture = (name: string): string => fs.readFileSync(path.join(root, 'test/fixtures', name), 'utf8');

test('golden flow: record, replay offline, fix, keep, check', async (t) => {
  const missing = ['postgres', 'redis-server'].filter((c) => spawnSync('which', [c]).status);
  if (missing.length) return t.skip(`${missing.join(', ')} not installed`);
  assert.ok(fs.existsSync(bin), `reproit binary missing at ${bin}: cargo build -p reproit-cli`);
  buildPackage();

  const buggy = fixture('app.mjs');
  const fixed = buggy.replace('row.price_cents.toFixed(0)', '(row.price_cents ?? 0).toFixed(0)');
  assert.notEqual(buggy, fixed);
  const { tmp, project, run } = newProject('reproit-node-', 'app.mjs', buggy);
  const appFile = path.join(project, 'app.mjs');
  const mock = http.createServer((_q, r) => r.end('{"rate": 1.5}'));
  const svc = path.join(tmp, 'svc');
  try {
    const url = startServices(svc);
    const db = new pg.Client({ connectionString: url['DATABASE_URL'] });
    await db.connect();
    await db.query('CREATE TABLE orders (id int primary key, item text not null, price_cents int)');
    await db.query("INSERT INTO orders VALUES (7, 'lamp', NULL), (8, 'desk', 4900)");
    await db.end();
    const redis = await createClient({ url: url['REDIS_URL'] }).connect();
    await redis.set('discount:7', '10');
    await redis.quit();
    const mockUrl = `http://127.0.0.1:${await listen(mock)}`;

    initProject(run, project);

    await runProxy(project, { ...process.env, ...url, MOCK_URL: mockUrl }, async (port) => {
      assert.equal((await fetch(`http://127.0.0.1:${port}/orders/7`)).status, 500);
      assert.equal((await fetch(`http://127.0.0.1:${port}/orders/8`)).status, 200);
    });
    stopServices(svc);
    mock.close();
    mock.closeAllConnections();

    const list = bugs(run);
    assert.equal(list.length, 1, JSON.stringify(list));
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
    mock.close();
    stopServices(svc);
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

// `pg` writes a `Date` in the timezone of the process, so the call key depends on it.
test('a capture recorded in UTC replays on a machine in another timezone', async (t) => {
  if (['initdb', 'redis-server'].some((c) => spawnSync('which', [c]).status)) return t.skip('no db');
  buildPackage();
  const buggy = fixture('audit.mjs');
  const { tmp, project, run } = newProject('reproit-tz-', 'app.mjs', buggy);
  const svc = path.join(tmp, 'svc');
  try {
    const url = startServices(svc);
    const db = new pg.Client({ connectionString: url['DATABASE_URL'] });
    await db.connect();
    await db.query('CREATE TABLE audits (at timestamptz not null, coupon text)');
    await db.end();
    initProject(run, project);
    await runProxy(project, { ...process.env, ...url, TZ: 'UTC' }, async (port) => {
      assert.equal((await fetch(`http://127.0.0.1:${port}/audit`)).status, 500);
    });
    stopServices(svc);
    const id = bugs(run)[0]!.id;
    const { DATABASE_URL, REDIS_URL, ...offline } = process.env;
    const replay = () => {
      const report = JSON.parse(run([id, '--json'], { ...offline, TZ: 'America/Los_Angeles' }).stdout);
      return [report.result, report.upstream_sockets];
    };
    assert.deepEqual(replay(), ['still_fails', 0]);
    fs.writeFileSync(path.join(project, 'app.mjs'), buggy.replace('coupon.trim()', "(coupon ?? '').trim()"));
    assert.deepEqual(replay(), ['fixed', 0]);
  } finally {
    stopServices(svc);
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

type Step = { sql: string; execute: boolean; params: { text?: string }[] };
type Capture = { effects: { call: { postgres?: { steps: Step[] } } }[] };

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
  const { tmp, project, run } = newProject('reproit-pg-', 'app.mjs', fixture('overlap.mjs'));
  const svc = path.join(tmp, 'svc');
  // Starts the proxy and the app, sends two requests at once, and returns the ambiguous drops.
  const record = async (url: Record<string, string>, extra: NodeJS.ProcessEnv): Promise<number> =>
    recordStats(await runProxy(project, { ...process.env, ...url, ...extra }, async (port) => {
      const ask = async (i: number) => (await fetch(`http://127.0.0.1:${port}/o/${i}`)).status;
      assert.deepEqual(await Promise.all([ask(1), ask(2)]), [500, 500]);
    })).dropped_ambiguous;
  try {
    const url = startServices(svc);
    initProject(run, project, false);

    assert.equal(await record(url, { NO_TAG: '1' }), 2, 'without the tagger both requests drop');
    fs.rmSync(path.join(project, '.reproit/captures'), { recursive: true, force: true });
    assert.equal(await record(url, {}), 0, 'with the tagger nothing drops');
    const list = bugs(run);
    assert.deepEqual(list.map((b) => b.target).sort(), ['/o/1', '/o/2']);
    for (const { id, target } of list) {
      const n = target.slice(-1);
      const sql = openCapture(project, id).effects.flatMap((e) => e.call.postgres?.steps ?? []);
      const mine = sql.filter((s) => s.execute && s.sql.includes(`mark${n}`));
      assert.equal(mine.length, 6, `pg, class config, Drizzle, Prisma, cursor, stream: ${n}`);
      assert.ok(!sql.some((s) => s.sql.includes(`mark${3 - Number(n)}`)), 'no foreign query');
      const named = sql.filter((s) => s.execute && s.sql.includes('AS named'));
      const params = named.map((s) => s.params[0]?.text);
      assert.deepEqual(params, [`param${n}`, `param${n}`], 'both named statements, and no others');
    }
    stopServices(svc);
    const { DATABASE_URL, REDIS_URL, ...offline } = process.env;
    for (const { id } of list) {
      const report = JSON.parse(run([id, '--json'], { ...offline, SOLO: '1' }).stdout);
      assert.deepEqual([report.result, report.upstream_sockets], ['still_fails', 0], JSON.stringify(report));
    }
  } finally {
    stopServices(svc);
    fs.rmSync(tmp, { recursive: true, force: true, maxRetries: 10, retryDelay: 300 });
  }
});

type RedisCall = { call: { redis?: { args: { text?: string }[] } } };

test('checkouts under health traffic: Redis and Postgres tags keep all 10 captures', {
  timeout: 240_000,
}, async (t) => {
  if (['initdb', 'redis-server'].some((c) => spawnSync('which', [c]).status)) return t.skip('no db');
  buildPackage();
  const { tmp, project, run } = newProject('reproit-redis-', 'app.mjs', fixture('checkout.mjs'));
  const svc = path.join(tmp, 'svc');
  // Health checks every 15 ms, and 10 checkouts in overlapping pairs. Returns the record stats.
  const record = async (url: Record<string, string>, extra: NodeJS.ProcessEnv) =>
    recordStats(await runProxy(project, { ...process.env, ...url, ...extra }, async (port) => {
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
    }));
  try {
    const url = startServices(svc);
    initProject(run, project, false);

    const untagged = await record(url, { NO_REDIS_TAG: '1' });
    t.diagnostic(`without the Redis tagger: ${JSON.stringify(untagged)}`);
    assert.ok(untagged.dropped_ambiguous > 0, 'the negative control drops captures');
    assert.deepEqual(Object.keys(untagged.ambiguous_by_protocol), ['redis']);
    fs.rmSync(path.join(project, '.reproit/captures'), { recursive: true, force: true });
    const tagged = await record(url, {});
    t.diagnostic(`with the Redis tagger: ${JSON.stringify(tagged)}`);
    assert.deepEqual([tagged.dropped_ambiguous, tagged.captures], [0, 10], JSON.stringify(tagged));
    const list = bugs(run);
    const want = Array.from({ length: 10 }, (_, i) => `/checkout/${i + 1}`);
    assert.deepEqual(list.map((b) => b.target).sort(), want.sort());
    for (const { id, target } of list) {
      const n = target.split('/').pop();
      const effects = openCapture(project, id).effects as unknown as RedisCall[];
      const keys = effects.map((e) => e.call.redis?.args[1]?.text).filter((k) => k !== undefined);
      assert.deepEqual(keys.sort(), [`cart:${n}`, `cart:${n}`, `rl:${n}`], `capture of ${target}`);
    }
  } finally {
    stopServices(svc);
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
  const { tmp, project, run } = newProject('reproit-typed-', 'app.mjs', TYPED_APP);
  const columns = ['id', 'amount', 'ratio', 'big', 'paid', 'discount', 'meta'];
  const typed = {
    columns,
    rows: [[7, 2900, 0.25, 5_000_000_000, true, null, { plan: 'pro' }]],
    types: [null, null, null, null, null, 'int4', null],
  };
  try {
    initProject(run, project);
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

// Fastify runs `onRequest` first, and NestJS runs its middleware there. Its query must be recorded.
const HOOK_APP = `
import Fastify from 'fastify';
import pg from 'pg';
import { fastifyPlugin, instrumentPg } from '@reproit/node';

instrumentPg(pg);
const pool = new pg.Pool({ connectionString: process.env.DATABASE_URL, max: 1 });
const app = Fastify();
await app.register(fastifyPlugin);
app.addHook('onRequest', async (request) => {
  request.workspace = (await pool.query('SELECT 7 AS id')).rows[0];
});
app.get('/pages', async (request) => {
  const { rows } = await pool.query('SELECT $1::int AS workspace', [request.workspace.id]);
  throw new Error('no page in workspace ' + rows[0].workspace);
});
await app.listen({ port: Number(process.env.PORT), host: '127.0.0.1' });
`;

test('fastify: a query in an onRequest hook is recorded and replays', async (t) => {
  if (['initdb', 'redis-server'].some((c) => spawnSync('which', [c]).status)) return t.skip('no db');
  buildPackage();
  const { tmp, project, run } = newProject('reproit-hook-', 'app.mjs', HOOK_APP);
  const svc = path.join(tmp, 'svc');
  try {
    const url = startServices(svc);
    initProject(run, project);
    const log = await runProxy(project, { ...process.env, ...url }, async (port) => {
      assert.equal((await fetch(`http://127.0.0.1:${port}/pages`)).status, 500);
    });
    const stats = recordStats(log) as ReturnType<typeof recordStats> & { dropped_unattributed: number };
    assert.deepEqual([stats.captures, stats.dropped_unattributed], [1, 0], JSON.stringify(stats));
    stopServices(svc);
    const { DATABASE_URL, REDIS_URL, ...offline } = process.env;
    const report = JSON.parse(run([bugs(run)[0]!.id, '--json'], offline).stdout);
    assert.deepEqual([report.result, report.upstream_sockets], ['still_fails', 0], JSON.stringify(report));
  } finally {
    stopServices(svc);
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

// Replay adds `content-length: 0` to a GET, and Express 4 then parses that empty body.
const EXPRESS4_APP = `
import express from 'express4';
import { expressErrors, expressMiddleware } from '@reproit/node';

const app = express();
app.use(expressMiddleware());
app.use(express.json());
app.get('/x', () => { throw new TypeError('route bug'); });
app.use(expressErrors());
app.listen(Number(process.env.PORT), '127.0.0.1');
`;

test('express 4: a GET with a JSON content type replays its own error', async () => {
  assert.ok(fs.existsSync(bin), `reproit binary missing at ${bin}: cargo build -p reproit-cli`);
  buildPackage();
  const { tmp, project, run } = newProject('reproit-express4-', 'app.mjs', EXPRESS4_APP);
  try {
    initProject(run, project);
    await runProxy(project, process.env, async (port) => {
      const headers = { 'content-type': 'application/json' };
      assert.equal((await fetch(`http://127.0.0.1:${port}/x`, { headers })).status, 500);
    });
    const report = JSON.parse(run([bugs(run)[0]!.id, '--json']).stdout);
    const got = [report.result, report.error?.kind, report.error?.message];
    assert.deepEqual(got, ['still_fails', 'TypeError', 'route bug'], JSON.stringify(report));
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

const LENGTH_APP = `import express from 'express';
import { expressErrors, expressMiddleware } from '@reproit/node';
const app = express();
app.use(expressMiddleware());
app.post('/length', (req, res) => {
  if (req.headers['content-length'] === undefined) throw new Error('length required');
  res.end('ok');
});
app.post('/sized', (req, res) => {
  if (req.headers['transfer-encoding'] === undefined) throw new Error('chunked required');
  res.end('ok');
});
app.use(expressErrors());
app.listen(Number(process.env.PORT), '127.0.0.1');
`;

/** The status of a raw POST, so that the test decides the framing headers. */
const rawPost = (port: number, target: string, rest: string): Promise<number> =>
  new Promise((resolve, reject) => {
    const sock = net.connect(port, '127.0.0.1');
    let got = '';
    sock.on('data', (d) => (got += d)).on('error', reject)
      .on('end', () => resolve(Number(got.split(' ')[1])));
    sock.write(`POST ${target} HTTP/1.1\r\nhost: a\r\nconnection: close\r\n${rest}`);
  });

// Replay sent a length with every request, so unfixed code that needs one gave a false `fixed`.
test('replay keeps the framing of the request, so unfixed code still fails', async () => {
  buildPackage();
  const { tmp, project, run } = newProject('reproit-frame-', 'app.mjs', LENGTH_APP);
  try {
    initProject(run, project, false);
    const chunked = 'transfer-encoding: chunked\r\n\r\n2\r\nhi\r\n0\r\n\r\n';
    await runProxy(project, process.env, async (port) => {
      assert.equal(await rawPost(port, '/length?chunked', chunked), 500);
      assert.equal(await rawPost(port, '/length?none', '\r\n'), 500);
      assert.equal(await rawPost(port, '/sized', 'content-length: 2\r\n\r\nhi'), 500);
    });
    const list = bugs(run);
    assert.equal(list.length, 3, JSON.stringify(list));
    const verdicts = list.map(({ id, target }) =>
      [target, JSON.parse(run([id, '--json']).stdout).result]);
    assert.deepEqual(verdicts.sort(), [['/length?chunked', 'still_fails'],
      ['/length?none', 'still_fails'], ['/sized', 'still_fails']]);
    const file = path.join(project, 'app.mjs');
    fs.writeFileSync(file, LENGTH_APP.replaceAll('throw new Error', 'void new Error'));
    for (const { id } of list) assert.equal(JSON.parse(run([id, '--json']).stdout).result, 'fixed');
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});
