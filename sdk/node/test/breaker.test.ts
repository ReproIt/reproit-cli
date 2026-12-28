// An engine that hangs may cost one request its budget, and not every request.
import assert from 'node:assert/strict';
import http from 'node:http';
import { after, test } from 'node:test';
import express from 'express';
import Fastify from 'fastify';
import Koa from 'koa';
import { FakeControl, listen, useFake } from './fake.ts';

const HUNG = ['start', 'skip', 'end'];
const fake = await useFake({ mode: 'record', silent: HUNG });
const shim = await import('../src/index.ts');
const { Control } = await import('../src/control.ts');
after(() => fake.close());

const took = async (fn: () => Promise<unknown>): Promise<number> => {
  const began = performance.now();
  await fn();
  return performance.now() - began;
};
const sleep = (ms: number): Promise<void> => new Promise((r) => setTimeout(r, ms));
/** Waits until the cooldown is over. A Node timer can fire up to 1 ms early. */
const cooldown = (): Promise<void> => sleep(Control.cooldownMs + 20);
const FAST_MS = 500;

test('a hung engine costs one budget, then every adapter skips it until one probe gets a reply', async () => {
  Control.cooldownMs = 3_000;
  let ran = 0;
  const web = shim.withReproit(async () => { ran++; return new Response('ok'); });
  const viaWeb = async (): Promise<void> => assert.equal(await (await web(new Request('http://a.local/x'))).text(), 'ok');
  const app = express();
  app.use(shim.expressMiddleware());
  app.get('/x', (_q, res) => { ran++; res.end('ok'); });
  const expressServer = http.createServer(app);
  const fastify = Fastify();
  await fastify.register(shim.fastifyPlugin);
  fastify.get('/x', async () => { ran++; return 'ok'; });
  const koa = new Koa();
  koa.use(shim.koaMiddleware());
  koa.use((ctx) => { ran++; ctx.body = 'ok'; });
  const koaServer = http.createServer(koa.callback());
  const urls = [`http://127.0.0.1:${await listen(expressServer)}/x`,
    `${await fastify.listen({ port: 0, host: '127.0.0.1' })}/x`,
    `http://127.0.0.1:${await listen(koaServer)}/x`];
  const get = async (url: string): Promise<void> => assert.equal(await (await fetch(url)).text(), 'ok');
  const job = async (): Promise<void> => assert.equal(await shim.runOp('mail', 1, (n) => { ran++; return n; }), 1);
  try {
    const first = await took(viaWeb);
    assert.ok(first < 2_600, `the first request took ${first} ms`);
    for (const run of [viaWeb, job, ...urls.map((url) => () => get(url))]) {
      for (let i = 0; i < 3; i++) {
        const ms = await took(run);
        assert.ok(ms < FAST_MS, `a later op took ${ms} ms`);
      }
    }
    assert.deepEqual([ran, fake.of('start').length], [16, 1]);

    await cooldown();
    const times = await Promise.all([viaWeb, job, () => get(urls[0]!), () => get(urls[1]!), () => get(urls[2]!),
      viaWeb].map(took));
    assert.equal(times.filter((ms) => ms > FAST_MS).length, 1, `one probe: ${times}`);
    assert.equal(fake.of('start').length, 2);
    assert.ok(await took(viaWeb) < FAST_MS, 'a failed probe opens the breaker again');
    assert.equal(fake.of('start').length, 2);

    fake.opts.silent = [];
    await cooldown();
    for (const run of [viaWeb, job, () => get(urls[0]!), () => get(urls[2]!)]) await run();
    assert.equal(fake.of('start').length, 6, 'recording goes on');
    await fake.frame('end', 6);
    // An op that the engine sees late must not stay open, and a close would make it a crash.
    const ends = new Map(fake.of('end').map((e) => [e.op, e.outcome.status]));
    assert.deepEqual(fake.of('start').map((s) => ends.get(s.op)), [499, 499, 200, 200, 200, 200]);
    assert.equal(fake.connections, 1);
  } finally {
    expressServer.close();
    expressServer.closeAllConnections();
    koaServer.close();
    koaServer.closeAllConnections();
    await fastify.close();
  }
});

/** A control with its own fake engine. `ask` starts an op with a budget of 200 ms. */
async function engine(opts: FakeControl['opts'], replay = false) {
  const own = new FakeControl(opts);
  const ctl = new Control('127.0.0.1', Number((await own.listen()).split(':')[1]), replay);
  let n = 0;
  const ask = () => ctl.start(() => ({ t: 'start', op: `op-${++n}`, req: { target: '/' } }), 200);
  return { own, ask };
}

test('an engine that says no hello opens the breaker too, and one probe says hello again', async () => {
  Control.cooldownMs = 600;
  const { own, ask } = await engine({ mode: 'record', silent: ['hello'] });
  try {
    assert.ok(await took(() => Promise.all([ask(), ask()])) < 450);
    assert.ok(await took(async () => { for (let i = 0; i < 20; i++) await ask(); }) < 100);
    assert.equal(own.of('hello').length, 1);
    await cooldown();
    const times = await Promise.all([ask, ask, ask].map(took));
    assert.equal(times.filter((ms) => ms > 100).length, 1, `one probe: ${times}`);
    own.opts.silent = [];
    await cooldown();
    assert.equal((await ask())?.t, 'ok');
    assert.equal((await ask())?.t, 'ok');
    assert.equal(own.of('hello').length, 3);
  } finally {
    own.close();
  }
});

test('an engine that goes away during a probe closes the breaker, for the short retry rule', async () => {
  Control.cooldownMs = 300;
  const { own, ask } = await engine({ mode: 'record', silent: ['start'] });
  assert.equal(await ask(), null);
  await cooldown();
  const probe = ask();
  own.close();
  assert.ok(await took(() => probe) < 150);
  assert.ok(await took(ask) < 100);
});

test('replay never skips: each op asks the engine and waits', async () => {
  const { own, ask } = await engine({ mode: 'replay', silent: ['start'] }, true);
  try {
    for (let i = 1; i <= 3; i++) {
      assert.ok(await took(ask) > 150);
      assert.equal(own.of('start').length, i);
    }
    assert.equal(own.of('end').length, 0, 'a late start must not become a verdict');
  } finally {
    own.close();
  }
});
