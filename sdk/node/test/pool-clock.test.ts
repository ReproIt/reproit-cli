import assert from 'node:assert/strict';
import fs from 'node:fs';
import { createRequire } from 'node:module';
import os from 'node:os';
import path from 'node:path';
import { after, test } from 'node:test';
import { useFake } from './fake.ts';

const fake = await useFake({ mode: 'record' });
const shim = await import('../src/index.ts');
const { als, newCtx } = await import('../src/context.ts');
shim.install();

const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'reproit-pool-'));
after(() => {
  fake.close();
  fs.rmSync(dir, { recursive: true, force: true });
});
/** A clock read of `sequelize-pool`, as on a release or in its idle timer. */
const file = path.join(dir, 'node_modules/sequelize-pool/lib/Pool.js');
fs.mkdirSync(path.dirname(file), { recursive: true });
fs.writeFileSync(file, 'module.exports = () => Date.now();\n');
const pool = createRequire(file)(file) as () => number;

const MARKERS = { 'reproit:clock': ['app'] };

test('record: the pool takes no tick, and the end frame says so', async () => {
  const n = fake.of('end').length;
  await shim.runOp('job', {}, () => [pool(), Date.now()]);
  const { clock, values } = (await fake.frame('end', n + 1))['ticks'];
  assert.equal(clock.length, 1);
  assert.deepEqual(values, { ...MARKERS, 'reproit:real-sequelize-pool': ['real'] });
});

// A warm pool in production started its idle timer in an earlier request. In a replay the timer
// starts in the replayed request, and can fire there.
test('replay: an extra read of the pool does not shift the clock of the app', () => {
  const values = { ...MARKERS, 'reproit:real-sequelize-pool': ['real'] };
  als.run(newCtx('op', 't', { clock: [1_000, 2_000], values }), () => {
    assert.equal(Date.now(), 1_000);
    assert.ok(pool() > 1_000_000);
    assert.equal(Date.now(), 2_000);
  });
});

test('replay of a capture of SDK 0.4: the pool read takes its tick, as at record', () => {
  als.run(newCtx('op', 't', { clock: [1_000, 2_000, 3_000], values: MARKERS }), () => {
    assert.equal(Date.now(), 1_000);
    assert.ok(pool() > 1_000_000, 'the pool gets the real time');
    assert.equal(Date.now(), 3_000);
  });
});
