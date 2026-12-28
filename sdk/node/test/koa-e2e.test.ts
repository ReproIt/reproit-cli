import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';
import { test, type TestContext } from 'node:test';
import pg from 'pg';
import { bin, bugs, buildPackage, initProject, newProject, recordStats, root, runProxy,
  startServices, stopServices } from './project.ts';

interface App {
  fixture: string;
  schema: string;
  /** The POST bodies that fail, sent at once. */
  failing: object[];
  fix: [string, string];
  message: RegExp;
}

/** Records the failing requests, stops the database, replays each capture offline, applies the
 *  fix, keeps one capture, and runs the check against the fixed and the buggy app. */
async function golden(t: TestContext, app: App): Promise<void> {
  const missing = ['initdb', 'redis-server'].filter((c) => spawnSync('which', [c]).status);
  if (missing.length) return t.skip(`${missing.join(', ')} not installed`);
  assert.ok(fs.existsSync(bin), `reproit binary missing at ${bin}: cargo build -p reproit-cli`);
  buildPackage();
  const buggy = fs.readFileSync(path.join(root, 'test/fixtures', app.fixture), 'utf8');
  const fixed = buggy.replace(...app.fix);
  assert.notEqual(buggy, fixed);
  const { tmp, project, run } = newProject('reproit-koa-', 'app.mjs', buggy);
  const appFile = path.join(project, 'app.mjs');
  const svc = path.join(tmp, 'svc');
  try {
    const url = startServices(svc);
    const db = new pg.Client({ connectionString: url['DATABASE_URL'] });
    await db.connect();
    await db.query(app.schema);
    await db.end();
    initProject(run, project, false);
    const log = await runProxy(project, { ...process.env, ...url }, async (port) => {
      const post = async (body: object): Promise<number> => (await fetch(`http://127.0.0.1:${port}/x`,
        { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify(body) })).status;
      const statuses = await Promise.all(app.failing.map(post));
      assert.deepEqual(statuses, app.failing.map(() => 500));
    });
    stopServices(svc);
    assert.equal(recordStats(log).dropped_ambiguous, 0, 'each call has its tag');
    const list = bugs(run);
    assert.equal(list.length, app.failing.length, JSON.stringify(list));
    const { DATABASE_URL, REDIS_URL, ...offline } = process.env;
    const replay = (id: string) => JSON.parse(run([id, '--json'], offline).stdout);
    for (const { id } of list) {
      const failing = replay(id);
      const seen = [failing.result, failing.upstream_sockets, failing.error?.kind];
      assert.deepEqual(seen, ['still_fails', 0, 'TypeError'], JSON.stringify(failing));
      assert.match(failing.error.message, app.message);
      assert.equal(failing.different_failure, undefined, JSON.stringify(failing));
    }
    fs.writeFileSync(appFile, fixed);
    for (const { id } of list) assert.equal(replay(id).result, 'fixed', JSON.stringify(replay(id)));
    const { id } = list[0]!;
    assert.equal(run(['keep', id]).status, 0);
    const pass = run(['check'], offline);
    assert.equal(pass.status, 0, pass.stdout + pass.stderr);
    assert.match(pass.stdout, /PASS/);
    fs.writeFileSync(appFile, buggy);
    const regress = run(['check'], offline);
    assert.equal(regress.status, 1);
    assert.match(regress.stdout, /REGRESSION/);
  } finally {
    stopServices(svc);
    fs.rmSync(tmp, { recursive: true, force: true, maxRetries: 10, retryDelay: 300 });
  }
}

test('golden flow on Koa 2 with Knex: record, replay offline, fix, keep, check', { timeout: 240_000 },
  (t) => golden(t, {
    fixture: 'koa-knex.mjs',
    schema: `CREATE TABLE orders (id int primary key, price_cents int);
      CREATE TABLE audits (order_id int not null, at timestamptz not null);
      INSERT INTO orders VALUES (7, NULL), (8, NULL)`,
    failing: [{ id: 7 }, { id: 8 }],
    fix: ['order.price_cents.toFixed(0)', '(order.price_cents ?? 0).toFixed(0)'],
    message: /toFixed/,
  }));

test('golden flow on Koa 3 with Sequelize: record, replay offline, fix, keep, check', { timeout: 240_000 },
  (t) => golden(t, {
    fixture: 'koa-sequelize.mjs',
    schema: `CREATE TABLE documents (id uuid primary key, title text, note text,
      "createdAt" timestamptz not null, "updatedAt" timestamptz not null)`,
    failing: [{ title: 'one' }, { title: 'two' }],
    fix: ['found.note.toLowerCase()', "(found.note ?? '').toLowerCase()"],
    message: /toLowerCase/,
  }));
