import assert from 'node:assert/strict';
import { after, test } from 'node:test';
import express from 'express';
import Fastify from 'fastify';
import { useFake, type FakeControl, type Json } from './fake.ts';

const fake: FakeControl = await useFake({ mode: 'record' });
const shim = await import('../src/index.ts');
const big = 'x'.repeat(4 * 1024 * 1024 + 1);

const app = express();
app.use(shim.expressMiddleware());
app.get('/j', (_req, res) => res.status(201).set('x-a', '1').json({ n: 7 }));
app.get('/big', (_req, res) => res.send(big));
const server = app.listen(0, '127.0.0.1');
await new Promise((r) => server.once('listening', r));
const base = `http://127.0.0.1:${(server.address() as { port: number }).port}`;
const fast = Fastify();
await fast.register(shim.fastifyPlugin);
fast.get('/j', async () => ({ n: 7 }));

const web = shim.withReproit(async () => Response.json({ n: 7 }, { status: 202 }));
const ended = async (run: () => Promise<unknown>): Promise<Json> => {
  const n = fake.of('end').length;
  await run();
  return (await fake.frame('end', n + 1)).outcome;
};
const wire = { text: '{"n":7}' };
const hdrs = (o: Json): Json => Object.fromEntries(o.response.headers);

test('capture flag on: express, fastify, and web send the exact response', async () => {
  fake.opts.capture = true;
  const ex = await ended(() => fetch(`${base}/j`).then((r) => r.text()));
  assert.equal(ex.response.status, 201);
  assert.deepEqual(ex.response.body, wire);
  assert.equal(hdrs(ex)['x-a'], '1');
  assert.match(hdrs(ex)['content-type'], /^application\/json/);
  const fa = await ended(() => fast.inject('/j'));
  assert.deepEqual([fa.response.status, fa.response.body], [200, wire]);
  const wb = await ended(async () => (await web(new Request('http://a.local/j'))).text());
  assert.deepEqual([wb.response.status, wb.response.body], [202, wire]);
  assert.match(hdrs(wb)['content-type'], /^application\/json/);
});

test('capture flag off: no response in end', async () => {
  fake.opts.capture = false;
  assert.equal((await ended(() => fetch(`${base}/j`).then((r) => r.text()))).response, undefined);
  assert.equal((await ended(() => fast.inject('/j'))).response, undefined);
  assert.equal((await ended(() => web(new Request('http://a.local/j')))).response, undefined);
});

test('capture flag on: a body over 4 MiB sends no response, a job sends its result', async () => {
  fake.opts.capture = true;
  const o = await ended(() => fetch(`${base}/big`).then((r) => r.text()));
  assert.deepEqual([o.status, o.response], [200, undefined]);
  const job = await ended(() => shim.runOp('nightly', { n: 1 }, () => 1));
  assert.deepEqual(job.response, { status: 200, headers: [], body: { text: '1' } });
});

after(() => { server.close(); void fast.close(); fake.close(); });
