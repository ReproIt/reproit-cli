import assert from 'node:assert/strict';
import http from 'node:http';
import type { AddressInfo } from 'node:net';
import { after, before, test } from 'node:test';
import express from 'express';
import fastify from 'fastify';
import { useFake, type Json } from './fake.ts';

const ticks = {
  clock: [1765800000000.5, 1765800000001],
  rand: [0.25],
  uuid: ['11111111-2222-4333-8444-555555555555'],
  env: { REPROIT_TEST_ENV: 'recorded', REPROIT_TEST_UNSET: null } };
const fake = await useFake({ mode: 'replay', ticks });
const shim = await import('../src/index.ts');

const app = express();
app.use(shim.expressMiddleware());
app.get('/t', (_req, res) => {
  res.json({
    clock: [Date.now(), new Date().getTime(), Date.now(), Date.now()],
    iso: new Date().toISOString(),
    rand: [Math.random(), Math.random(), Math.random()],
    uuid: [crypto.randomUUID(), crypto.randomUUID(), crypto.randomUUID()],
    env: ['ENV', 'UNSET', 'REAL'].map((n) => shim.env(`REPROIT_TEST_${n}`)),
    dated: new Date(2020, 1, 2).getFullYear(),
  });
});
let server: http.Server;
let base = '';
before(async () => {
  server = app.listen(0, '127.0.0.1');
  await new Promise((r) => server.once('listening', r));
  base = `http://127.0.0.1:${(server.address() as AddressInfo).port}`;
});
after(() => { server.close(); fake.close(); });

const call = async (op?: string): Promise<Response> =>
  fetch(`${base}/t`, { headers: op ? { 'x-reproit-op': op } : {} });

test('replay serves recorded ticks in order, then the exhaustion rules apply', async () => {
  process.env['REPROIT_TEST_REAL'] = 'real';
  const body = (await (await call('op-one')).json()) as Json;
  assert.deepEqual(body.clock, [1765800000000.5, 1765800000001, 1765800000001, 1765800000001]);
  assert.equal(body.dated, 2020);
  assert.equal(body.rand[0], 0.25);
  assert.equal(body.uuid[0], ticks.uuid[0]);
  assert.match(body.uuid[1], /^[0-9a-f]{8}(-[0-9a-f]{4}){2}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/);
  assert.equal(body.uuid[1][14], '4');
  assert.deepEqual(body.env, ['recorded', null, 'real']);
  for (const r of body.rand) assert.ok(r >= 0 && r < 1);
});

test('after the lists run out, values come from a PRNG seeded with the op ID', async () => {
  const a = (await (await call('op-two')).json()) as Json;
  const b = (await (await call('op-two')).json()) as Json;
  const c = (await (await call('op-three')).json()) as Json;
  assert.deepEqual([a.rand, a.uuid], [b.rand, b.uuid]);
  assert.equal(fake.of('start').at(-1)!.op, 'op-three');
  assert.deepEqual((await fake.frame('end')).ticks, {});
  assert.notDeepEqual(a.rand.slice(1), c.rand.slice(1));
});

test('a replayed request without a usable op ID fails closed', async () => {
  assert.equal((await call()).status, 500);
  assert.equal((await call('bad op!')).status, 500);
});

test('every adapter says that replay has no data for the request', async () => {
  const line = 'reproit: replay has no recorded data for this request. Run it with "reproit <id>".';
  const express = await (await call()).text();
  const web = await (await shim.withReproit(async () => new Response('ran'))(new Request('http://app.local/t'))).text();
  const fast = fastify();
  fast.register(shim.fastifyPlugin);
  fast.get('/t', async () => 'ran');
  const fastified = ((await fast.inject('/t')).json() as Json).message;
  await fast.close();
  const job = await shim.runOp('nightly', 1, () => 'ran').catch((e: Error) => e.message);
  assert.deepEqual([express, web, fastified, job], [line, line, line, line]);
});
