import assert from 'node:assert/strict';
import http from 'node:http';
import { Readable } from 'node:stream';
import { after, before, test } from 'node:test';
import { createGunzip, gzipSync } from 'node:zlib';
import Fastify, { type InjectOptions } from 'fastify';
import { useFake, type FakeControl, type Json } from './fake.ts';

const fake: FakeControl = await useFake({ mode: 'record' });
const shim = await import('../src/index.ts');

// What `tagSql` gave at each step of each request. A tag names the operation that a query joins.
const seen = new Map<string, string[]>();
const note = (request: { id: string }, step: string): void => {
  seen.set(request.id, [...(seen.get(request.id) ?? []), `${step} ${shim.tagSql('q')}`]);
};

const app = Fastify({ bodyLimit: 64 });
await app.register(shim.fastifyPlugin);
app.addHook('onRequest', async (request, reply) => {
  await new Promise((r) => setImmediate(r));
  note(request, 'onRequest');
  if (request.url === '/private') return reply.code(401).send({ no: 'entry' });
});
app.addHook('preParsing', async (request, _reply, payload) => {
  note(request, 'preParsing');
  return request.headers['content-encoding'] === 'gzip' ? payload.pipe(createGunzip()) : payload;
});
app.addHook('preValidation', async (request) => note(request, 'preValidation'));
app.addHook('preHandler', async (request) => note(request, 'preHandler'));
app.all('/echo', async (request) => {
  note(request, 'handler');
  return { id: request.id, body: request.body ?? null };
});
app.post('/private', async () => 'never');

let base = '';
before(async () => { base = await app.listen({ port: 0, host: '127.0.0.1' }); });
after(async () => { await app.close(); fake.close(); });

/** Sends each part as its own chunk and packet. No part and no length means a chunked empty body. */
function post(path: string, parts: (string | Buffer)[], headers: http.OutgoingHttpHeaders = {}) {
  return new Promise<{ status: number; json: Json }>((resolve, reject) => {
    const req = http.request(`${base}${path}`, { method: 'POST', headers:
      { 'content-type': 'application/json', ...headers } }, (res) => {
      let text = '';
      res.on('data', (d) => (text += d)).on('end', () =>
        resolve({ status: res.statusCode ?? 0, json: JSON.parse(text) as Json }));
    });
    req.on('error', reject);
    void (async () => {
      req.flushHeaders();
      for (const part of parts) {
        await new Promise((r) => setTimeout(r, 20));
        req.write(part);
      }
      req.end();
    })();
  });
}

const STEPS = ['onRequest', 'preParsing', 'preValidation', 'preHandler', 'handler'];
const inOp = (id: string, op: string): void =>
  assert.deepEqual(seen.get(id), STEPS.map((s) => `${s} /*reproit:${op}*/ q`));

test('a later onRequest hook and every later step join the operation', async () => {
  const slow = ['{"a":', '[1,', '2]}'];
  const cases: [string[], unknown, string, http.OutgoingHttpHeaders][] = [
    [slow, { a: [1, 2] }, slow.join(''), {}],
    [['{}'], {}, '{}', { 'content-length': 2 }],
    [[], null, '', { 'content-type': 'text/plain' }],
    [[], null, '', { 'content-type': 'text/plain', 'content-length': 0 }],
  ];
  for (const [parts, body, raw, headers] of cases) {
    const starts = fake.of('start').length;
    const res = await post('/echo', parts, headers);
    assert.equal(res.status, 200, JSON.stringify(res.json));
    assert.deepEqual(res.json['body'] || null, body);
    const start = await fake.frame('start', starts + 1);
    assert.deepEqual(start['req'].body, { text: raw });
    inOp(res.json['id'], start['op']);
  }
});

test('a body over bodyLimit is still a 413, with a length or in chunks', async () => {
  const long = JSON.stringify({ a: 'x'.repeat(100) });
  for (const headers of [{}, { 'content-length': long.length }]) {
    const ends = fake.of('end').length;
    assert.equal((await post('/echo', [long], headers)).status, 413);
    assert.equal((await fake.frame('end', ends + 1))['outcome'].status, 413);
  }
});

test('a later preParsing hook can replace the payload, and the raw body is recorded', async () => {
  const raw = gzipSync('{"zip":true}');
  const starts = fake.of('start').length;
  const res = await post('/echo', [raw], { 'content-encoding': 'gzip' });
  assert.deepEqual(res.json['body'], { zip: true });
  const start = await fake.frame('start', starts + 1);
  assert.deepEqual(start['req'].body, { b64: raw.toString('base64') });
  inOp(res.json['id'], start['op']);
});

test('a reply from a later onRequest hook ends the operation once', async () => {
  const ends = fake.of('end').length;
  assert.equal((await post('/private', ['{}'])).status, 401);
  assert.equal((await fake.frame('end', ends + 1))['outcome'].status, 401);
  await new Promise((r) => setTimeout(r, 100));
  assert.equal(fake.of('end').length, ends + 1);
});

// `inject` runs the app without a socket. Its request is not an `IncomingMessage`.
test('inject answers, and its body is recorded and reaches the handler', { timeout: 5_000 }, async () => {
  const json = { 'content-type': 'application/json' };
  const chunked = { ...json, 'transfer-encoding': 'chunked' };
  const split = { end: true, split: true, error: false, close: false };
  const cases: [InjectOptions, unknown, string][] = [
    [{ payload: { a: 1 } }, { a: 1 }, '{"a":1}'],
    [{ payload: '{"a":2}', headers: json, simulate: split }, { a: 2 }, '{"a":2}'],
    [{ payload: Readable.from(['{"a"', ':3}'].map((x) => Buffer.from(x))), headers: chunked },
      { a: 3 }, '{"a":3}'],
    [{ payload: Readable.from([]), headers: { ...chunked, 'content-type': 'text/plain' } }, null, ''],
    [{}, null, ''],
  ];
  for (const [options, body, raw] of cases) {
    const starts = fake.of('start').length;
    const res = await app.inject({ method: 'POST', url: '/echo', ...options });
    assert.equal(res.statusCode, 200, res.body);
    assert.deepEqual(res.json<Json>()['body'] || null, body);
    const start = await fake.frame('start', starts + 1);
    assert.deepEqual(start['req'].body, { text: raw });
    inOp(res.json<Json>()['id'], start['op']);
  }
  const big = await app.inject({ method: 'POST', url: '/echo', payload: { a: 'x'.repeat(100) } });
  assert.equal(big.statusCode, 413);
});
