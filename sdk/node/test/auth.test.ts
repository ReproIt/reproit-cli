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
fake.close();
