// The real proxy with handlers that do not wait: many requests overlap and some fail.
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';
import { test } from 'node:test';
import { bin, bugs, buildPackage, initProject, newProject, openCapture, recordStats, runProxy,
  startServices, stopServices } from './project.ts';

// The app counts the `start` frames that it sends with the permission, so the test can tell that
// it did run with it.
const APP = `
import net from 'node:net';
import express from 'express';
import pg from 'pg';
import * as redis from 'redis';
import { expressErrors, expressMiddleware, instrumentPg, instrumentRedis } from '@reproit/node';

let unwaited = 0;
const write = net.Socket.prototype.write;
net.Socket.prototype.write = function (data, ...rest) {
  if (typeof data === 'string' && data.includes('"no_wait":true')) unwaited++;
  return write.call(this, data, ...rest);
};
instrumentPg(pg);
instrumentRedis(redis);
const pool = new pg.Pool({ connectionString: process.env.DATABASE_URL, max: 8 });
const cache = await redis.createClient({ url: process.env.REDIS_URL }).connect();
const app = express();
app.use(expressMiddleware());
app.get('/o/:id', async (req, res) => {
  const id = Number(req.params.id);
  await cache.set('first:' + id, 'x');
  await pool.query('SELECT pg_sleep($1::float8 / 1000)::text, $2::int AS mark', [id % 7 * 5, id]);
  await cache.get('last:' + id);
  if (id % 3 === 0) throw new Error('boom ' + id);
  res.end('ok');
});
app.get('/unwaited', (_req, res) => res.end(String(unwaited)));
app.use(expressErrors());
app.listen(Number(process.env.PORT), '127.0.0.1');
`;

type Effects = { call: { redis?: { args: { text?: string }[] };
  postgres?: { steps: { execute: boolean; params: { text?: string }[] }[] } } }[];
const REQUESTS = 60;
const AT_ONCE = 10;

test('overlapping requests with no wait: each capture has exactly its own calls', {
  timeout: 240_000,
}, async (t) => {
  if (['initdb', 'redis-server'].some((c) => spawnSync('which', [c]).status)) return t.skip('no db');
  assert.ok(fs.existsSync(bin), `reproit binary missing at ${bin}: cargo build -p reproit-cli`);
  buildPackage();
  const { tmp, project, run } = newProject('reproit-nowait-', 'app.mjs', APP);
  const svc = path.join(tmp, 'svc');
  try {
    const url = startServices(svc);
    initProject(run, project, false);
    let unwaited = 0;
    const log = await runProxy(project, { ...process.env, ...url }, async (port) => {
      const get = (p: string) => fetch(`http://127.0.0.1:${port}${p}`);
      let next = 0;
      const client = async (): Promise<void> => {
        for (let id = ++next; id <= REQUESTS; id = ++next) {
          assert.equal((await get(`/o/${id}`)).status, id % 3 === 0 ? 500 : 200);
        }
      };
      await Promise.all(Array.from({ length: AT_ONCE }, client));
      unwaited = Number(await (await get('/unwaited')).text());
    });
    assert.ok(unwaited > 0, 'the engine gave the permission');
    const stats = recordStats(log) as unknown as Record<string, unknown>;
    const dropped = Object.entries(stats).filter(([k, v]) => k.startsWith('dropped') && v !== 0);
    assert.deepEqual([dropped, stats['captures']], [[], REQUESTS / 3], JSON.stringify(stats));
    const list = bugs(run);
    assert.equal(list.length, REQUESTS / 3);
    for (const { id, target } of list) {
      const n = target.split('/').pop()!;
      const effects = openCapture(project, id).effects as unknown as Effects;
      const keys = effects.flatMap((e) => e.call.redis?.args[1]?.text ?? []);
      assert.deepEqual(keys, [`first:${n}`, `last:${n}`], `capture of ${target}`);
      const marks = effects.flatMap((e) => e.call.postgres?.steps ?? [])
        .filter((s) => s.execute).map((s) => s.params[1]?.text);
      assert.deepEqual(marks, [n], `capture of ${target}`);
    }
  } finally {
    stopServices(svc);
    fs.rmSync(tmp, { recursive: true, force: true, maxRetries: 10, retryDelay: 300 });
  }
});
