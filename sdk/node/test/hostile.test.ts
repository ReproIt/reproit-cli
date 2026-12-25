// Values of the app that do not copy, throw, or never settle. The live request must not notice.
import assert from 'node:assert/strict';
import { after, test } from 'node:test';
import { useFake, type Json } from './fake.ts';
import { assertEngineAccepts, assertRecorded, builders, cases, closed, hostileErrors, throwing } from './hostile.ts';

const fake = await useFake({ mode: 'record' });
const shim = await import('../src/index.ts');
const { Control } = await import('../src/control.ts');
after(() => fake.close());

test('every shared case has one builder', () => {
  assert.deepEqual(cases.map((c) => c.name).sort(), Object.keys(builders).sort());
});

for (const { name, recorded } of cases) {
  test(`${name}: the request gets its own value, and the engine gets strict JSON`, async () => {
    const value = builders[name]!();
    const n = fake.of('end').length;
    const got: unknown[] = [];
    const handler = shim.withReproit(async () => {
      got.push(shim.verifyAuth('jwt', () => value), shim.recordValue('v', () => value));
      await value;
      shim.recordValue('v', () => 'later');
      return new Response('ok');
    });
    assert.equal(await (await handler(new Request('http://app.local/x'))).text(), 'ok');
    assert.ok(got.length === 2 && got.every((v) => Object.is(v, value)), 'the very same value');
    const end = await fake.frame('end', n + 1);
    assertEngineAccepts(end);
    assertRecorded(recorded, end.ticks.auth[0], end.ticks.values.v[0]);
    assert.equal(end.ticks.values.v[1], 'later', 'the order of later reads stays');
  });
}

test('claims are copied at the call, so a later change is not recorded', async () => {
  const n = fake.of('end').length;
  await shim.runOp('job', {}, () => {
    const claims: Json = shim.verifyAuth('jwt', () => ({ sub: 'u1' }));
    claims['sub'] = 'changed';
    claims['self'] = claims;
  });
  assert.deepEqual((await fake.frame('end', n + 1)).ticks.auth, [{ sub: 'u1' }]);
});

test('a closed proxy, a rejection, and a lazy thenable reach the app as they are', async () => {
  const n = fake.of('end').length;
  let started = 0;
  const lazy = { then(ok: (v: unknown) => void) { started++; ok('row'); } };
  const proxy = closed();
  const boom = new Error('down');
  await shim.runOp('job', {}, async () => {
    assert.equal(shim.verifyAuth('jwt', () => proxy), proxy);
    const failing = Promise.reject(boom);
    assert.equal(shim.verifyAuth('jwt', () => failing), failing);
    await assert.rejects(failing, (e) => e === boom);
    assert.equal(shim.recordValue('q', () => lazy), lazy);
    assert.equal(started, 0, 'the shim started the query');
    assert.equal(await lazy, 'row');
    assert.equal(shim.recordValue(Symbol('name') as unknown as string, () => 1), 1);
  });
  const { auth, values } = (await fake.frame('end', n + 1)).ticks;
  assert.deepEqual([auth, values], [[null, null], undefined]);
});

test('an error that throws from its own fields stays the error of the app', async () => {
  for (const err of hostileErrors()) {
    const n = fake.of('end').length;
    const fail = async (): Promise<never> => { throw err; };
    const same = (e: unknown): boolean => e === err;
    await shim.runOp('job', {}, fail).then(() => assert.fail(), (e) => assert.ok(same(e)));
    await shim.withReproit(fail)(new Request('http://app.local/x')).then(() => assert.fail(), (e) => assert.ok(same(e)));
    for (const end of [await fake.frame('end', n + 1), await fake.frame('end', n + 2)]) {
      const { kind, message, frame } = end.outcome.error as Json;
      assert.deepEqual([typeof kind, typeof message, frame === null || typeof frame === 'string'], ['string', 'string', true]);
      assertEngineAccepts(end);
    }
  }
});

test('a result, a reason, and metadata that throw change nothing', async () => {
  const hostile = closed();
  const handler = shim.withReproit((() => hostile) as unknown as () => Response);
  assert.ok(await handler(new Request('http://app.local/x')).then(() => false, (e: Error) => e.message === 'trap'),
    'an async function reads `then` of its result, with or without the shim');
  assert.equal(await shim.withReproit((() => undefined) as unknown as () => Response)(new Request('http://app.local/x')), undefined);
  await shim.runOp('job', {}, () => shim.captureNow({ toString: throwing } as unknown as string));
  const seen = await shim.withReproitJob('meta', (_p, meta) => meta)(null, { id: 7, bad: { toString: throwing } });
  assert.deepEqual(seen, { id: '7' });
});

test('a frame that is no JSON or too long never throws, and its op still ends', async () => {
  const ctl = new Control('127.0.0.1', Number(process.env['REPROIT_CONTROL']!.split(':')[1]));
  assert.equal(await ctl.connect(2_000), 'up');
  const outcome = { status: 500, error: null };
  for (const ticks of [{ auth: [10n] }, { env: { BIG: 'x'.repeat(9 << 20) } }]) {
    const n = fake.of('end').length;
    assert.equal((await ctl.call({ t: 'end', op: 'op-1', outcome, ticks }, 2_000))?.t, 'ok');
    const { id: _id, ...end } = await fake.frame('end', n + 1);
    assert.deepEqual(end, { t: 'end', op: 'op-1', outcome: { status: 499, error: null }, ticks: {} });
  }
});
