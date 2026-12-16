import assert from 'node:assert/strict';
import { after, test } from 'node:test';
import { useFake } from './fake.ts';

Object.assign(process.env, {
  REPROIT_MODE: 'replay', REPROIT_REPLAY_JOB: 'job', REPROIT_REPLAY_OP: 'op-v' });
const ticks = { values: { cache: [null, 'ada'], flags: [{ beta: true }] } };
const fake = await useFake({ mode: 'replay', ticks, payload: { text: '{}' } });
const shim = await import('../src/index.ts');
after(() => fake.close());

test('replay serves recorded values in order, then falls back to fn', async () => {
  const live = (): string => 'live';
  const out = await shim.runOp('job', {}, () => [
    shim.recordValue('cache', live),
    shim.recordValue('cache', live),
    shim.recordValue('cache', live),
    shim.recordValue('flags', live),
    shim.recordValue('flags', live),
  ]);
  assert.deepEqual(out, [null, 'ada', 'live', { beta: true }, 'live']);
});

test('an unknown name and a name like a prototype key call fn', async () => {
  const out = await shim.runOp('job', {}, () => [
    shim.recordValue('never', () => 'a'),
    shim.recordValue('constructor', () => 'b'),
  ]);
  assert.deepEqual(out, ['a', 'b']);
  assert.deepEqual((await fake.frame('end')).ticks, {});
});
