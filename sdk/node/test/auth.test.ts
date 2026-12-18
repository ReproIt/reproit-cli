import assert from 'node:assert/strict';
import { test } from 'node:test';
import { useFake } from './fake.ts';

const fake = await useFake({ mode: 'record' });
const shim = await import('../src/index.ts');
const { als, newCtx } = await import('../src/context.ts');

const never = (): never => assert.fail('verify must not run on replay');

test('verifyAuth outside an op calls verify', () => {
  assert.equal(shim.verifyAuth('a', (t) => `${t}!`), 'a!');
});

test('record keeps claims and null for a failure, never the token', () => {
  const ctx = newCtx('op1', 't1');
  const bad = new Error('expired');
  als.run(ctx, () => {
    assert.deepEqual(shim.verifyAuth('secret-jwt', () => ({ sub: 'u1' })), { sub: 'u1' });
    assert.throws(() => shim.verifyAuth('secret-jwt', () => { throw bad; }), (e) => e === bad);
  });
  assert.deepEqual(ctx.rec.auth, [{ sub: 'u1' }, null]);
  assert.ok(!JSON.stringify(ctx.rec).includes('secret-jwt'));
});

test('replay serves claims in order and fails closed on null or exhaustion', () => {
  const ctx = newCtx('op2', 't2', { auth: [{ sub: 'u1' }, null] });
  als.run(ctx, () => {
    assert.deepEqual(shim.verifyAuth('x', never), { sub: 'u1' });
    assert.throws(() => shim.verifyAuth('x', never), shim.AuthReplayError);
    assert.throws(() => shim.verifyAuth('x', never), shim.AuthReplayError);
  });
});

// The recorded ticks go to the engine as JSON, so replay sees them only after a round trip.
const replayOf = (ctx: ReturnType<typeof newCtx>) =>
  newCtx('replay', 't', JSON.parse(JSON.stringify({ auth: ctx.rec.auth })));

test('an async verify records the resolved claims, and replay serves them', async () => {
  const ctx = newCtx('op3', 't3');
  const claims = await als.run(ctx, () => shim.verifyAuth('jwt', async () => ({ sub: 'u2' })));
  assert.deepEqual(claims, { sub: 'u2' });
  const replay = replayOf(ctx);
  assert.deepEqual(await als.run(replay, async () => shim.verifyAuth('jwt', never)), { sub: 'u2' });
});

test('an async verify that rejects records null, and replay fails closed', async () => {
  const ctx = newCtx('op4', 't4');
  const bad = new Error('expired');
  await assert.rejects(als.run(ctx, () => shim.verifyAuth('jwt', async () => { throw bad; })),
    (e) => e === bad);
  assert.deepEqual(ctx.rec.auth, [null]);
  const replay = replayOf(ctx);
  await assert.rejects(als.run(replay, async () => shim.verifyAuth('jwt', never)),
    shim.AuthReplayError);
});
fake.close();

test('concurrent async verifies keep call order, and an unsettled one replays as a failure',
  async () => {
    const ctx = newCtx('op5', 't5');
    let late: (v: unknown) => void = () => {};
    const slow = als.run(ctx, () => shim.verifyAuth('a', () => new Promise((r) => { late = r; })));
    const fast = als.run(ctx, () => shim.verifyAuth('b', async () => ({ sub: 'fast' })));
    void als.run(ctx, () => shim.verifyAuth('c', () => new Promise(() => {})));
    assert.deepEqual(await fast, { sub: 'fast' });
    late({ sub: 'slow' });
    await slow;
    assert.deepEqual(ctx.rec.auth, [{ sub: 'slow' }, { sub: 'fast' }, null]);
    const replay = replayOf(ctx);
    await als.run(replay, async () => {
      assert.deepEqual(shim.verifyAuth('a', never), { sub: 'slow' });
      assert.deepEqual(shim.verifyAuth('b', never), { sub: 'fast' });
      assert.throws(() => shim.verifyAuth('c', never), shim.AuthReplayError);
    });
  });
