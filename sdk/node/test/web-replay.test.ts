import assert from 'node:assert/strict';
import { after, test } from 'node:test';
import { useFake, type Json } from './fake.ts';

Object.assign(process.env, {
  REPROIT_MODE: 'replay', REPROIT_REPLAY_JOB: 'nightly', REPROIT_REPLAY_OP: 'job-op-1' });
const ticks = { clock: [1765800000000.5], uuid: ['11111111-2222-4333-8444-555555555555'] };
const fake = await useFake({ mode: 'replay', ticks, payload: { text: '{"n":42}' } });
const shim = await import('../src/index.ts');
after(() => fake.close());

const handler = shim.withReproit(async (req: Request) =>
  Response.json({ now: Date.now(), id: crypto.randomUUID(), body: await req.text() }));
const call = (headers: Record<string, string>): Promise<Response> =>
  handler(new Request('http://app.local/r', { method: 'POST', body: 'hi', headers }));

test('web wrapper replay: op from the header, ticks served, no op fails closed', async () => {
  const res = await call({ 'x-reproit-op': 'op-web' });
  assert.deepEqual(await res.json(), { now: ticks.clock[0], id: ticks.uuid[0], body: 'hi' });
  assert.equal((await fake.frame('start')).op, 'op-web');
  assert.deepEqual((await fake.frame('end')).ticks, {});
  assert.equal((await call({})).status, 500);
});

test('web wrapper replay: the response is always captured', async () => {
  const n = fake.of('end').length;
  await call({ 'x-reproit-op': 'op-resp' });
  const { response } = (await fake.frame('end', n + 1)).outcome;
  assert.deepEqual([response.status, response.body], [200, { text: response.body.text }]);
  assert.equal(JSON.parse(response.body.text).body, 'hi');
});

test('runOp replay: the first matching call gets the recorded op and payload', async () => {
  const n = fake.of('start').length;
  const seen: Json[] = [];
  const job = (p: Json): number => (seen.push(p), Date.now());
  await shim.runOp('other', { n: 1 }, job);
  assert.equal(await shim.runOp('nightly', { n: 2 }, job), ticks.clock[0]);
  await shim.runOp('nightly', { n: 3 }, job);
  assert.deepEqual(seen, [{ n: 1 }, { n: 42 }, { n: 3 }]);
  const start = await fake.frame('start', n + 1);
  assert.deepEqual([start.op, start.req.target, start.req.body], ['job-op-1', '/nightly',
    { text: '{"n":2}' }]);
  assert.equal(fake.of('start').length, n + 1);
});
