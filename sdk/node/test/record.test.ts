import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import http from 'node:http';
import type { AddressInfo } from 'node:net';
import { after, before, describe, test } from 'node:test';
import express from 'express';
import Fastify from 'fastify';
import { useFake, type FakeControl, type Json } from './fake.ts';

const fake: FakeControl = await useFake({ mode: 'record' });
const shim = await import('../src/index.ts');
const sink = http.createServer((req, res) => res.end(String(req.headers['x-reproit-op'])));
await new Promise<void>((r) => sink.listen(0, '127.0.0.1', r));
const sinkUrl = `http://127.0.0.1:${(sink.address() as AddressInfo).port}`;

async function handlers(send: (body: Json) => void): Promise<void> {
  const tagged = shim.tagSql('SELECT 1');
  const first = Date.now();
  const rid = crypto.randomUUID();
  const viaNode = await new Promise<string>((resolve) =>
    http.get(`${sinkUrl}/x`, (r) => r.setEncoding('utf8').once('data', resolve)));
  const viaFetch = await (await fetch(`${sinkUrl}/y`)).text();
  const second = new Date().getTime();
  shim.env('REPROIT_TEST_ENV');
  send({ tagged, first, second, rand: Math.random(), rid, viaNode, viaFetch });
}

const app = express();
app.use(shim.expressMiddleware());
app.use(express.json());
app.get('/ok', (_req, res) => void handlers((b) => res.json(b)));
app.post('/echo', (req, res) => res.json({ body: req.body }));
app.post('/raw', (req, res) => {
  const chunks: Buffer[] = [];
  req.on('data', (c) => chunks.push(c)).on('end', () => res.send(Buffer.concat(chunks)));
});
app.get('/slow/:ms', async (req, res) => {
  await new Promise((r) => setTimeout(r, Number(req.params.ms)));
  res.json({ rid: crypto.randomUUID() });
});
app.get('/boom', async () => {
  await Promise.resolve();
  throw new TypeError('price is null');
});
app.use(shim.expressErrors());

const fast = Fastify();
await fast.register(shim.fastifyPlugin);
fast.get('/ok', async () => new Promise((r) => void handlers(r)));
fast.post('/echo', async (req) => ({ body: req.body }));
fast.get('/boom', async () => { throw new RangeError('fast boom'); });

let base = '';
let fastBase = '';
let server: http.Server;
before(async () => {
  server = app.listen(0, '127.0.0.1');
  await new Promise((r) => server.once('listening', r));
  base = `http://127.0.0.1:${(server.address() as AddressInfo).port}`;
  fastBase = await fast.listen({ port: 0, host: '127.0.0.1' });
});
after(async () => { server.close(); await fast.close(); sink.close(); fake.close(); });

describe('record mode', () => {
  test('hello and outside-op behavior is untouched', async () => {
    const hello = await fake.frame('hello');
    const { version } = JSON.parse(readFileSync(new URL('../package.json', import.meta.url), 'utf8'));
    assert.deepEqual([hello.sdk, hello.version], ['node', version]);
    assert.equal(shim.tagSql('SELECT 1'), 'SELECT 1');
    assert.equal(shim.env('REPROIT_TEST_ENV'), undefined);
    assert.equal(typeof Date(), 'string');
    assert.ok(new Date() instanceof Date);
  });

  for (const [name, url] of [['express', () => base], ['fastify', () => fastBase]] as const) {
    test(`${name}: start and end frames, ticks, and outbound tags`, async () => {
      process.env['REPROIT_TEST_ENV'] = 'blue';
      const before = fake.of('start').length;
      const headers = { 'X-Custom': 'Yes', 'x-reproit-trace': 'tr-1' };
      const res = await fetch(`${url()}/ok?a=1`, { headers });
      const body = (await res.json()) as Json;
      const start = await fake.frame('start', before + 1);
      assert.match(start.op, /^[0-9a-f]{16}$/);
      assert.deepEqual([start.trace, start.parent], ['tr-1', undefined]);
      const { method, target, body: sent } = start.req;
      assert.deepEqual([method, target, sent], ['GET', '/ok?a=1', { text: '' }]);
      assert.ok(start.req.headers.some((h: string[]) => h[0] === 'x-custom' && h[1] === 'Yes'));
      assert.equal(body.tagged, `/*reproit:${start.op}*/ SELECT 1`);
      assert.deepEqual([body.viaNode, body.viaFetch], [start.op, start.op]);
      const end = await fake.frame('end', before + 1);
      assert.deepEqual(end.outcome, { status: 200, error: null });
      assert.deepEqual(end.ticks.clock.slice(0, 2), [body.first, body.second]);
      const { rand, uuid, env } = end.ticks;
      assert.deepEqual([rand, uuid, env], [[body.rand], [body.rid], { REPROIT_TEST_ENV: 'blue' }]);
    });

    test(`${name}: unhandled exception gives a 500 and an error identity`, async () => {
      const before = fake.of('end').length;
      assert.equal((await fetch(`${url()}/boom`)).status, 500);
      const end = await fake.frame('end', before + 1);
      assert.equal(end.outcome.status, 500);
      assert.equal(end.outcome.error.kind, name === 'express' ? 'TypeError' : 'RangeError');
      assert.match(end.outcome.error.frame, /^test\/record\.test\.ts:\d+$/);
    });

    test(`${name}: JSON body is captured and the app still parses it`, async () => {
      const before = fake.of('start').length;
      const res = await fetch(`${url()}/echo`, { method: 'POST', body: '{"a":[1,2]}',
        headers: { 'content-type': 'application/json' } });
      assert.deepEqual(await res.json(), { body: { a: [1, 2] } });
      assert.deepEqual((await fake.frame('start', before + 1)).req.body, { text: '{"a":[1,2]}' });
    });
  }

  test('binary bodies are base64 and reach the app byte for byte', async () => {
    const bytes = Buffer.from([0xff, 0xfe, 0x00, 0x80]);
    const before = fake.of('start').length;
    const res = await fetch(`${base}/raw`, { method: 'POST', body: bytes });
    assert.deepEqual(Buffer.from(await res.arrayBuffer()), bytes);
    const sent = (await fake.frame('start', before + 1)).req.body;
    assert.deepEqual(sent, { b64: bytes.toString('base64') });
  });

  test('concurrent operations keep separate contexts', async () => {
    const [a, b] = await Promise.all([fetch(`${base}/slow/80`), fetch(`${base}/slow/10`)]);
    const ja = (await a.json()) as Json;
    const jb = (await b.json()) as Json;
    const ends = (): Json[] =>
      fake.of('end').filter((e) => [ja.rid, jb.rid].includes(e.ticks.uuid[0]));
    for (let i = 0; i < 200 && ends().length < 2; i++) await new Promise((r) => setTimeout(r, 10));
    assert.deepEqual(ends().map((e) => e.ticks.uuid).sort(), [[ja.rid], [jb.rid]].sort());
    assert.notEqual(ends()[0]!.op, ends()[1]!.op);
  });
});
