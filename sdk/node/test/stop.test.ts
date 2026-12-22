// A stop signal that comes right after an answer or a finished job must not lose its `end`.
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import path from 'node:path';
import { after, test } from 'node:test';
import { FakeControl, type Json } from './fake.ts';
import { root } from './project.ts';

const controls: FakeControl[] = [];
after(() => controls.forEach((c) => c.close()));

const APPS: Record<string, string> = {
  express: `const app = express();
    app.use(shim.expressMiddleware());
    app.get('/x', (_q, res) => { stopAt(res); res.status(500).json({ n: 1 }); });
    listen(http.createServer(app));`,
  'express, all bytes in write': `const app = express();
    app.use(shim.expressMiddleware());
    app.get('/x', (_q, res) => {
      res.status(500).set('content-length', '2').write('ab', () => stop());
    });
    listen(http.createServer(app));`,
  fastify: `const app = Fastify();
    await app.register(shim.fastifyPlugin);
    app.get('/x', async (_q, reply) => { stopAt(reply.raw); throw new Error('boom'); });
    await app.ready();
    listen(app.server);`,
  web: `const handle = shim.withReproit(async () => Response.json({ n: 1 }, { status: 500 }));
    listen(http.createServer(async (_q, res) => {
      const out = await handle(new Request('http://a.local/x'));
      stopAt(res);
      res.writeHead(out.status).end(Buffer.from(await out.arrayBuffer()));
    }));`,
};

/** Runs `body` in a child app. `stop` ends it with SIGKILL, so that nothing can run after it. */
function child(control: string, body: string) {
  const code = `import http from 'node:http';
    import express from 'express';
    import Fastify from 'fastify';
    import * as shim from ${JSON.stringify(path.join(root, 'src/index.ts'))};
    const stop = () => process.kill(process.pid, 'SIGKILL');
    // The kernel has the whole response when 'end' returns. 'finish' and 'close' come later.
    const stopAt = (res) => {
      const { end } = res;
      res.end = (...args) => { end.apply(res, args); stop(); };
    };
    const listen = (s) => s.listen(0, '127.0.0.1', () => console.log(s.address().port));
    ${body}`;
  const app = spawn(process.execPath, ['--input-type=module', '-e', code], { cwd: root,
    env: { ...process.env, REPROIT_CONTROL: control }, stdio: ['ignore', 'pipe', 'inherit'] });
  const exit = new Promise<NodeJS.Signals | null>((r) => app.once('exit', (_c, sig) => r(sig)));
  const port = new Promise<number>((r) => app.stdout.once('data', (d) => r(Number(d))));
  return { app, exit, port };
}

async function control(capture: boolean): Promise<[FakeControl, string]> {
  const fake = new FakeControl({ mode: 'record', capture, muteEnd: true });
  controls.push(fake);
  return [fake, await fake.listen()];
}

for (const [name, app] of Object.entries(APPS)) {
  for (const capture of [false, true]) {
    test(`${name}: end is sent before the answer (response capture ${capture})`, async () => {
      const [fake, address] = await control(capture);
      const { exit, port } = child(address, app);
      assert.equal((await fetch(`http://127.0.0.1:${await port}/x`)).status, 500);
      assert.equal(await exit, 'SIGKILL');
      const end = await fake.frame('end') as Json;
      assert.equal(end.outcome.status, 500);
      assert.equal(end.outcome.response !== undefined, capture);
    });
  }
}

test('jobs: end is sent before the job settles', async () => {
  const [fake, address] = await control(true);
  const { exit } = child(address, `const job = shim.withReproitJob('mail', (n) => {
      if (n % 2) throw new Error('boom');
      return 'x'.repeat(3 * 1024 * 1024);
    });
    await Promise.allSettled([0, 1, 2, 3].map((n) => job(n)));
    stop();`);
  assert.equal(await exit, 'SIGKILL');
  await fake.frame('end', 4);
  const statuses = fake.of('end').map((e) => e.outcome.status as number);
  assert.deepEqual(statuses.sort(), [200, 200, 500, 500]);
});

test('an app whose proxy is gone still answers, and stops at once', async () => {
  const [fake, address] = await control(false);
  const { app, exit, port } = child(address, `const app = express();
    app.use(shim.expressMiddleware());
    app.get('/x', (_q, res) => res.status(500).end());
    const server = http.createServer(app);
    process.once('SIGTERM', () => { server.close(); server.closeAllConnections(); });
    listen(server);`);
  const url = `http://127.0.0.1:${await port}/x`;
  assert.equal((await fetch(url)).status, 500);
  fake.close();
  assert.equal((await fetch(url)).status, 500);
  const began = performance.now();
  app.kill('SIGTERM');
  assert.equal(await exit, null, 'the app ended by itself');
  assert.ok(performance.now() - began < 5_000);
});
