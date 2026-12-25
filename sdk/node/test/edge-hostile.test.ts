// The hostile values of the app in the recorders that run in process, without an engine.
import assert from 'node:assert/strict';
import { after, test } from 'node:test';
import { xchacha20poly1305 } from '@noble/ciphers/chacha.js';
import { fakeCloud, type Json } from './fake.ts';
import { assertEngineAccepts, assertRecorded, builders, cases, hostileErrors, throwing } from './hostile.ts';

const cloud = await fakeCloud('reproit_live_test');
const env = { REPROIT_KEY: 'ab'.repeat(32), REPROIT_API_KEY: 'reproit_live_test', REPROIT_CLOUD_URL: cloud.url };
Object.assign(process.env, env);
const edge = await import('../src/edge/index.ts');
const { withLambda } = await import('../src/serverless/index.ts');
after(() => cloud.close());

const KEY = Buffer.from(env.REPROIT_KEY, 'hex');
function captures(): Json[] {
  const all = [...cloud.blobs.values()].map((blob) =>
    JSON.parse(Buffer.from(xchacha20poly1305(KEY, blob.subarray(5, 29)).decrypt(blob.subarray(29))).toString()) as Json);
  cloud.blobs.clear();
  return all;
}

for (const { name, recorded } of cases) {
  test(`${name}: the edge recorder keeps the response and uploads strict JSON`, async () => {
    const value = builders[name]!();
    const waits: Promise<unknown>[] = [];
    const handler = edge.withEdgeReproit(async () => {
      assert.equal(edge.verifyAuth('jwt', () => value), value);
      assert.equal(edge.recordValue('v', () => value), value);
      await value;
      return new Response('bad', { status: 500 });
    }, { cooldownSecs: 0 });
    const res = await handler(new Request('http://w.local/x'), env, { waitUntil: (p) => void waits.push(p) });
    assert.equal(await res.text(), 'bad');
    await Promise.all(waits);
    const [cap] = captures();
    assert.ok(cap);
    assertEngineAccepts(cap);
    assertRecorded(recorded, cap.ticks.auth[0], cap.ticks.values.v[0]);
  });
}

test('an error that throws from its own fields stays the error of the app', async () => {
  for (const err of hostileErrors()) {
    const waits: Promise<unknown>[] = [];
    const fail = async (): Promise<never> => { throw err; };
    const handler = edge.withEdgeReproit(fail, { cooldownSecs: 0 });
    const web = async (): Promise<unknown> => handler(new Request('http://w.local/x'), env, { waitUntil: (p) => void waits.push(p) });
    for (const run of [web, () => withLambda(fail, { cooldownSecs: 0 })({}, {})]) {
      await run().then(() => assert.fail('it did not throw'), (e: unknown) => assert.ok(e === err));
      await Promise.all(waits);
      const [cap] = captures();
      assertEngineAccepts(cap!);
      assert.deepEqual([typeof cap!.outcome.error.kind, typeof cap!.outcome.error.message], ['string', 'string']);
    }
  }
});

test('a Lambda result with getters that throw reaches the caller', async () => {
  const result = { get statusCode() { return throwing(); }, get batchItemFailures() { return throwing(); } };
  const lambda = withLambda(async () => result);
  assert.ok(await lambda({}, {}) === result);
  assert.ok(await lambda({ httpMethod: 'GET', path: '/', requestContext: {} }, {}) === result);
});
