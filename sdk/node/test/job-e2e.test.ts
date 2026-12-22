import assert from 'node:assert/strict';
import { spawn, spawnSync } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';
import { test } from 'node:test';
import pg from 'pg';
import { createClient } from 'redis';
import type { Json } from './fake.ts';
import {
  bin,
  bugs,
  buildPackage,
  freePort,
  initProject,
  newProject,
  recordStats,
  root,
  runProxy,
  startServices,
  stopServices,
} from './project.ts';

const fixture = fs.readFileSync(path.join(root, 'test/fixtures/queue.mjs'), 'utf8');

/** Runs `reproit proxy -- node app.mjs` until `drive` is done or the app ends. */
async function record(project: string, env: NodeJS.ProcessEnv, drive?: () => Promise<void>) {
  const proxy = spawn(bin, ['proxy', '--', 'node', 'app.mjs'], {
    cwd: project,
    env,
    stdio: ['ignore', 'pipe', 'pipe'],
  });
  const out = { log: '', app: '' };
  proxy.stderr.on('data', (d) => (out.log += d));
  proxy.stdout.on('data', (d) => (out.app += d));
  const exit = new Promise<void>((r) => proxy.once('exit', () => r()));
  try {
    if (drive) {
      await drive();
      proxy.kill('SIGTERM');
    }
    await exit;
    return { ...out, code: proxy.exitCode };
  } finally {
    if (proxy.exitCode === null) proxy.kill('SIGKILL');
  }
}

test(
  'queue worker: record, replay with no queue, fix, keep, check',
  { timeout: 120_000 },
  async (t) => {
    if (['initdb', 'redis-server'].some((c) => spawnSync('which', [c]).status))
      return t.skip('no db');
    buildPackage();
    const { tmp, project, run } = newProject('reproit-job-', 'app.mjs', fixture);
    const write = (from: string, to: string): void => {
      assert.ok(fixture.includes(from), from);
      fs.writeFileSync(path.join(project, 'app.mjs'), fixture.replace(from, to));
    };
    const svc = path.join(tmp, 'svc');
    try {
      const url = startServices(svc);
      const db = new pg.Client({ connectionString: url.DATABASE_URL });
      await db.connect();
      await db.query('CREATE TABLE orders (id int primary key, price_cents int)');
      await db.query('CREATE TABLE charges (order_id int, total int, at_ms bigint)');
      await db.query('INSERT INTO orders VALUES (7, NULL), (8, 4900), (9, 5)');
      await db.end();
      initProject(run, project);
      fs.appendFileSync(
        path.join(project, '.reproit/config.toml'),
        '\n[record]\nsample_success_cooldown_secs = 60\n',
      );
      const queue = await createClient({ url: url.REDIS_URL }).connect();
      await queue.set('discount:9', '10');
      const env = { ...process.env, ...url, QUEUE_URL: url.REDIS_URL };
      const { log } = await record(project, env, async () => {
        for (const order of [7, 8, 9]) {
          await queue.rPush(
            'jobs',
            JSON.stringify({ id: `m-${order}`, data: { order, token: 'tk-secret-1' } }),
          );
        }
        const done = [];
        while (done.length < 3) done.push((await queue.blPop('done', 30))?.element);
        assert.deepEqual(done.sort(), ['m-7:failed', 'm-8:completed', 'm-9:completed']);
      });
      await queue.quit();
      stopServices(svc);
      const stats = recordStats(log);
      assert.deepEqual([stats.captures, stats.dropped_ambiguous], [3, 0], log);

      const { DATABASE_URL, REDIS_URL, QUEUE_URL, ...offline } = env;
      const replay = (id: string) => JSON.parse(run([id, '--json'], offline).stdout);
      const list = bugs(run) as { id: string; target: string; error: { kind: string } | null }[];
      assert.ok(list.every((b) => b.target === '/charge'));
      const of = (kind: string): string => list.find((b) => b.error?.kind === kind)!.id;
      const [crash, assertion] = [of('TypeError'), of('assertion')];
      const failing = replay(crash);
      assert.deepEqual(
        [failing.result, failing.upstream_sockets, failing.error?.kind],
        ['still_fails', 0, 'TypeError'],
      );
      assert.equal(replay(assertion).error?.message, 'negative total');

      // This fix writes the charge, which production never did, so replay asks for its reply.
      write('rows[0].price_cents.toFixed(0)', '(rows[0].price_cents ?? 0).toFixed(0)');
      const writes = replay(crash);
      assert.equal(writes.result, 'diverged', JSON.stringify(writes));
      const answer = `${writes.diverged.actual.key}={"columns":[],"rows":[],"command":"INSERT 0 1"}`;
      assert.match(run([crash, '--answer', answer], offline).stdout, /fixed/);
      const query = 'const discount = ';
      write(
        query,
        `if (rows[0].price_cents === null) return { order, skipped: true };\n  ${query}`,
      );
      const fixed = replay(crash);
      assert.deepEqual([fixed.result, fixed.upstream_sockets], ['fixed', 0]);
      const keep = run(['keep', crash], offline);
      assert.equal(keep.status, 0, keep.stdout + keep.stderr);
      assert.match(run(['check'], offline).stdout, /PASS/);
      fs.writeFileSync(path.join(project, 'app.mjs'), fixture);
      const regress = run(['check'], offline);
      assert.deepEqual([regress.status, /REGRESSION/.test(regress.stdout)], [1, true]);
      assert.equal(run(['remove', crash, '--kept-only']).status, 0);

      const good = JSON.parse(run(['bugs', '--success', '--json']).stdout).bugs[0].id;
      assert.equal(replay(good).result, 'pass');
      write('return { order, total,', 'return { order, total: total + 1,');
      const changed = replay(good);
      assert.equal(changed.result, 'regression');
      assert.deepEqual(changed.behavior.fields, [
        { path: '$.total', recorded: 4900, replayed: 4901 },
      ]);

      write('await replayJobs();', '');
      const cfg = path.join(project, '.reproit/config.toml');
      fs.writeFileSync(
        cfg,
        fs
          .readFileSync(cfg, 'utf8')
          .replace(/request_timeout_ms = \d+/, 'request_timeout_ms = 1500'),
      );
      const never = run([crash], offline);
      assert.equal(never.status, 2, 'a job that never ran has no verdict');
      assert.match(never.stderr, /did not run job "charge"/);
    } finally {
      stopServices(svc);
      fs.rmSync(tmp, { recursive: true, force: true, maxRetries: 10, retryDelay: 300 });
    }
  },
);

/** It once ended with exit code 13 before the job ran, since the shim socket held nothing open. */
test('cron script: Node stays up for the job, and replay runs it', async () => {
  buildPackage();
  const { tmp, project, run } = newProject(
    'reproit-cron-',
    'app.mjs',
    `
    import { withReproitJob } from '@reproit/node';
    const nightly = withReproitJob('nightly', ({ n }) => {
      console.log('ran', n);
      throw new RangeError('no rows');
    });
    await nightly({ n: 1 }).catch(() => { process.exitCode = 3; });`,
  );
  try {
    initProject(run, project);
    const { app, code } = await record(project, process.env);
    assert.deepEqual([app, code], ['ran 1\n', 3]);
    const report = JSON.parse(run([bugs(run)[0]!.id, '--json']).stdout);
    assert.deepEqual([report.result, report.error.kind], ['still_fails', 'RangeError']);
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test('a job that calls a service: --value and reproit trace', { timeout: 60_000 }, async () => {
  buildPackage();
  const port = await freePort();
  const worker = newProject(
    'reproit-worker-',
    'app.mjs',
    `
    import { recordValue, replayJobs, withReproitJob } from '@reproit/node';
    const bill = withReproitJob('bill', async ({ n }) => {
      const reply = await fetch('http://127.0.0.1:${port}/price/' + n);
      if (recordValue('flags', () => ({ skip: false })).skip) return 'skipped';
      return (await reply.json()).cents.toFixed(0);
    });
    await replayJobs();
    await bill({ n: 7 }).catch(() => {});`,
  );
  const prices = newProject(
    'reproit-prices-',
    'app.mjs',
    `
    import express from 'express';
    import { expressErrors, expressMiddleware } from '@reproit/node';
    const app = express();
    app.use(expressMiddleware());
    app.get('/price/:id', (req, res) => { throw new Error('no price ' + req.params.id); });
    app.use(expressErrors());
    app.use((_err, _req, res, _next) => res.status(500).json({ cents: null }));
    app.listen(Number(process.env.PORT), '127.0.0.1');`,
  );
  try {
    for (const { run, project } of [worker, prices]) {
      initProject(run, project);
      const hosts = `internal_hosts = ["127.0.0.1:${port}"]`;
      fs.appendFileSync(path.join(project, '.reproit/config.toml'), `\n[trace]\n${hosts}\n`);
    }
    await runProxy(
      prices.project,
      process.env,
      async () => {
        await record(worker.project, process.env);
      },
      port,
    );
    const { run } = worker;
    const [bug] = bugs(run) as { id: string; target: string; trace_id: string }[];
    const value = ['--value', 'flags={"skip":true}'];
    assert.match(run([bug!.id, ...value]).stdout, /fixed/);
    const services = [
      '--service',
      `worker=${worker.project}`,
      '--service',
      `prices=${prices.project}`,
    ];
    const trace = () => JSON.parse(run(['trace', bug!.trace_id, ...services, '--json']).stdout);
    const failing = trace();
    const results = failing.services.map((s: Json) => [s.service, s.caller, s.report.result]);
    assert.deepEqual(results.sort(), [
      ['prices', 'worker', 'still_fails'],
      ['worker', 'client', 'still_fails'],
    ]);
    assert.deepEqual([failing.result, failing.upstream_sockets], ['still_fails', 0]);
    const file = path.join(prices.project, 'app.mjs');
    const fix = fs
      .readFileSync(file, 'utf8')
      .replace(/throw new Error.*?;/, 'res.json({ cents: 5 });');
    fs.writeFileSync(file, fix);
    assert.equal(trace().result, 'fixed');
  } finally {
    for (const { tmp } of [worker, prices]) fs.rmSync(tmp, { recursive: true, force: true });
  }
});
