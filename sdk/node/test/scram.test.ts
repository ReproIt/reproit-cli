// A fresh `pg` connection logs in with SCRAM, whose nonce comes from `getRandomValues`. Inside an
// operation that nonce, and the clock of the logger, must stay out of the tape.
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';
import { after, test } from 'node:test';
import pg from 'pg';
import { useFake } from './fake.ts';
import { bin, bugs, buildPackage, initProject, newProject, runProxy, startServices,
  stopServices } from './project.ts';
import type { OpCtx } from '../src/context.ts';

const fake = await useFake({ mode: 'record' });
const { install } = await import('../src/core.ts');
const { als, newCtx } = await import('../src/context.ts');
install();
const { default: pino } = await import('pino');
after(() => fake.close());

const missing = (): boolean =>
  ['initdb', 'redis-server'].some((c) => spawnSync('which', [c]).status);
const TABLE = 'CREATE TABLE picks (small text, nonce_sized text, n int, id text, at bigint[])';

test('a connect in an op takes nothing from the tape and adds nothing to it', async (t) => {
  if (missing()) return t.skip('no db');
  const svc = fs.mkdtempSync(path.join(process.env['TMPDIR'] ?? '/tmp', 'reproit-scram-'));
  const clients: pg.Client[] = [];
  try {
    const url = { connectionString: startServices(svc)['DATABASE_URL'] };
    const db = new pg.Client(url);
    clients.push(db);
    await db.connect();
    await db.query(TABLE);
    const lines: string[] = [];
    const handler = async (connect: boolean): Promise<unknown[]> => {
      const hex = (n: number): string =>
        Buffer.from(crypto.getRandomValues(new Uint8Array(n))).toString('hex');
      const first = [hex(16), Date.now()] as const;
      if (connect) {
        const client = new pg.Client(url);
        const pool = new pg.Pool(url);
        await client.connect();
        assert.equal((await pool.query('SELECT 1 AS one')).rows[0].one, 1);
        pino({}, { write: (line: string) => void lines.push(line) }).info('connected');
        await Promise.all([client.end(), pool.end()]);
      }
      const row = [first[0], hex(18), crypto.getRandomValues(new Uint8Array(1)).length,
        crypto.randomUUID(), [first[1], Date.now()]];
      await db.query('INSERT INTO picks VALUES ($1, $2, $3, $4, $5)', row);
      return row;
    };
    const run = (ctx: OpCtx, connect: boolean): Promise<unknown[]> =>
      als.run(ctx, () => handler(connect));

    const recorded = newCtx('op', 't');
    const row = await run(recorded, true);
    assert.match(lines[0]!, /"time":\d+/);
    const [small, nonceSized, , id, at] = row as [string, string, number, string, number[]];
    const { clock, rand, uuid, values } = recorded.rec;
    assert.deepEqual([clock, rand, uuid], [at, [], [id]]);
    assert.deepEqual(Object.keys(values).sort(),
      ['reproit:random/1', 'reproit:random/16', 'reproit:random/18']);
    assert.deepEqual([values['reproit:random/16'], values['reproit:random/18']],
      [[small], [nonceSized]]);

    const src = { clock: [...clock], uuid: [...uuid],
      values: { ...values, 'reproit:clock': ['app'] } };
    for (const connect of [true, false]) {
      assert.deepEqual(await run(newCtx('op', 't', src), connect), row, `connect: ${connect}`);
    }
    const { rows } = await db.query(
      'SELECT count(*)::int AS n, count(DISTINCT picks) AS d FROM picks');
    assert.deepEqual([rows[0].n, Number(rows[0].d)], [3, 1]);
  } finally {
    await Promise.all(clients.map((c) => c.end()));
    stopServices(svc);
    fs.rmSync(svc, { recursive: true, force: true, maxRetries: 10, retryDelay: 300 });
  }
});

// Connects, logs, and inserts what it read. The replay proxy refuses an INSERT with other values.
const APP = `
import express from 'express';
import pg from 'pg';
import { randomInt } from 'node:crypto';
import { expressErrors, expressMiddleware, tagSql } from '@reproit/node';

const app = express();
app.use(expressMiddleware());
app.get('/pick', async () => {
  const { default: pino } = await import('pino');
  const client = new pg.Client({ connectionString: process.env.DATABASE_URL });
  await client.connect();
  pino({ level: 'silent' }).info('connected');
  pino({}, { write: () => {} }).info('connected');
  const hex = (n) => Buffer.from(crypto.getRandomValues(new Uint8Array(n))).toString('hex');
  const row = [hex(16), hex(18), randomInt(1000000), crypto.randomUUID(), [Date.now(), Date.now()]];
  await client.query(tagSql('INSERT INTO picks VALUES ($1, $2, $3, $4, $5)'), row);
  await client.end();
  throw new Error('no pick');
});
app.use(expressErrors());
app.listen(Number(process.env.PORT), '127.0.0.1');
`;

test('a request that connects and reads random values replays offline', async (t) => {
  if (missing()) return t.skip('no db');
  assert.ok(fs.existsSync(bin), `reproit binary missing at ${bin}: cargo build -p reproit-cli`);
  buildPackage();
  const { tmp, project, run } = newProject('reproit-scram-', 'app.mjs', APP);
  const svc = path.join(tmp, 'svc');
  try {
    const url = startServices(svc);
    const db = new pg.Client({ connectionString: url['DATABASE_URL'] });
    await db.connect();
    await db.query(TABLE);
    await db.end();
    initProject(run, project);
    await runProxy(project, { ...process.env, ...url }, async (port) => {
      assert.equal((await fetch(`http://127.0.0.1:${port}/pick`)).status, 500);
    });
    stopServices(svc);
    const id = bugs(run)[0]!.id;
    const { DATABASE_URL, REDIS_URL, ...offline } = process.env;
    const replay = (): unknown[] => {
      const report = JSON.parse(run([id, '--json'], offline).stdout);
      return [report.result, report.error?.message, report.upstream_sockets];
    };
    assert.deepEqual(replay(), ['still_fails', 'no pick', 0]);
    const file = path.join(project, 'app.mjs');
    const fixed = APP
      .replace("app.get('/pick', async () => {", "app.get('/pick', async (_q, res) => {")
      .replace("throw new Error('no pick');", 'res.end();');
    fs.writeFileSync(file, fixed);
    assert.equal(replay()[0], 'fixed'); // every value of the INSERT is the recorded one
    fs.writeFileSync(file, fixed.replace('randomInt(1000000)', '1'));
    assert.equal(replay()[0], 'diverged');
  } finally {
    stopServices(svc);
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});
