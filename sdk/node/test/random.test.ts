// `getRandomValues` and `randomInt` replay what they gave. Every other source of bytes, and every
// call of a driver, stays real.
import assert from 'node:assert/strict';
import nodeCrypto, { getRandomValues, randomInt, webcrypto } from 'node:crypto';
import { createRequire } from 'node:module';
import { after, test } from 'node:test';
import { promisify } from 'node:util';
import vm from 'node:vm';
import { useFake } from './fake.ts';
import type { OpCtx, Ticks } from '../src/context.ts';

const fake = await useFake({ mode: 'record' });
const shim = await import('../src/index.ts');
const { install, newId } = await import('../src/core.ts');
const { als, newCtx } = await import('../src/context.ts');
install();
after(() => fake.close());

const hex = (v: NodeJS.TypedArray): string =>
  Buffer.from(v.buffer, v.byteOffset, v.byteLength).toString('hex');
const tape = (ctx: OpCtx): Ticks => JSON.parse(JSON.stringify({ values: ctx.rec.values })) as Ticks;
const replay = (src: Ticks, op = 'op'): OpCtx => newCtx(op, 't', src);
const bytes = (n: number): string => hex(crypto.getRandomValues(new Uint8Array(n)));

function reads(): string[] {
  const offset = Buffer.alloc(32).subarray(5, 23);
  assert.equal(getRandomValues(offset), offset);
  const out = [
    crypto.getRandomValues(new Uint8Array(16)),
    offset,
    webcrypto.getRandomValues(new Uint32Array(4)),
    getRandomValues(new BigUint64Array(2)),
    crypto.getRandomValues(new Int16Array(3)),
  ].map(hex);
  return [...out, String(randomInt(10)), String(nodeCrypto.randomInt(-5, 5))];
}

test('record gives real bytes and keeps a copy, and replay gives the same', () => {
  const ctx = newCtx('op', 't');
  const first = als.run(ctx, reads);
  assert.notEqual(first[0], '0'.repeat(32));
  assert.deepEqual(Object.keys(ctx.rec.values).sort(), ['reproit:random-int/-5/5',
    'reproit:random-int/0/10', 'reproit:random/16', 'reproit:random/18',
    'reproit:random/6']);
  assert.equal(ctx.rec.values['reproit:random/16']!.length, 3); // three arrays of 16 bytes
  assert.deepEqual(ctx.rec.rand, []);
  assert.deepEqual(als.run(replay(tape(ctx)), reads), first);
});

test('each size has its own queue, and a spent or bad entry is deterministic', () => {
  const src = { values: {
    'reproit:random/4': ['aabbccdd'],
    'reproit:random/2': ['AABB', 'zz11', 'ab', '[redacted]'],
    'reproit:random-int/0/10': [10, 1.5, '3', 7],
  } };
  const run = (op: string): unknown[] => als.run(replay(src, op), () => [
    ...Array.from({ length: 4 }, () => bytes(2)), bytes(8), bytes(4), bytes(4),
    ...Array.from({ length: 4 }, () => randomInt(10)),
  ]);
  const got = run('op-a');
  assert.equal(got[5], 'aabbccdd');
  assert.equal(got[10], 7);
  for (const v of got.slice(7, 10) as number[]) assert.ok(Number.isInteger(v) && v >= 0 && v < 10);
  assert.deepEqual(run('op-a'), got);
  assert.notDeepEqual(run('op-b'), got);
  // The other sizes did not move the spent queue of 4 bytes.
  const alone = als.run(replay(src, 'op-a'), () => [bytes(4), bytes(4)]);
  assert.deepEqual(alone, got.slice(5, 7));
});

test('only 1 to 4096 bytes use the tape, and no other source does', () => {
  const ctx = newCtx('op', 't');
  als.run(ctx, () => {
    for (const n of [0, 4096, 4097, 65_536]) crypto.getRandomValues(new Uint8Array(n));
    nodeCrypto.randomBytes(16);
    nodeCrypto.randomFillSync(Buffer.alloc(16));
    Math.random();
  });
  assert.deepEqual(Object.keys(ctx.rec.values), ['reproit:random/4096']);
  assert.equal(ctx.rec.rand.length, 1);
});

test('the errors of the real functions stay, and record nothing', () => {
  const ctx = newCtx('op', 't');
  als.run(ctx, () => {
    assert.throws(() => crypto.getRandomValues(new Float32Array(1) as never),
      { name: 'TypeMismatchError' });
    assert.throws(() => crypto.getRandomValues(new Uint8Array(65_537)),
      { name: 'QuotaExceededError' });
    assert.throws(() => crypto.getRandomValues.call({} as never, new Uint8Array(1)),
      { code: 'ERR_INVALID_THIS' });
    assert.throws(() => (crypto.getRandomValues as () => void).call(crypto),
      { code: 'ERR_MISSING_ARGS' });
    assert.throws(() => randomInt(5, 5), { code: 'ERR_OUT_OF_RANGE' });
    assert.throws(() => randomInt(1.5), { code: 'ERR_INVALID_ARG_TYPE' });
    assert.throws(() => randomInt(0, 5, 'x' as never), { code: 'ERR_INVALID_ARG_TYPE' });
    assert.throws(() => randomInt(5, 5, () => {}), { code: 'ERR_OUT_OF_RANGE' });
  });
  assert.deepEqual(Object.keys(ctx.rec.values), []);
});

test('the callback forms keep the order of the calls and the context', async () => {
  const run = async (ctx: OpCtx): Promise<unknown[]> => als.run(ctx, async () => {
    const later = (max: number): Promise<number> => new Promise((resolve, reject) => {
      randomInt(max, (err, v) => {
        assert.equal(als.getStore(), ctx);
        if (err) reject(err);
        else resolve(v);
      });
    });
    const first = later(1_000_000);
    const sync = randomInt(0, 1_000_000);
    // `promisify` puts a Node frame between the app and the hook.
    const ranged = (promisify(randomInt) as (max: number) => Promise<number>)(1_000_000);
    return Promise.all([first, sync, ranged]);
  });
  const ctx = newCtx('op', 't');
  const got = await run(ctx);
  assert.deepEqual(ctx.rec.values['reproit:random-int/0/1000000'], got);
  assert.deepEqual(await run(replay(tape(ctx))), got);
});

test('the nonce of pg never reads from or adds to a tape', () => {
  const require = createRequire(createRequire(import.meta.url).resolve('pg'));
  const pg = require('./crypto/utils.js') as { randomBytes(n: number): Buffer };
  const recorded = newCtx('op', 't');
  als.run(recorded, () => pg.randomBytes(18));
  assert.deepEqual(Object.keys(recorded.rec.values), []);
  const planted = 'ab'.repeat(18);
  const ctx = replay({ values: { 'reproit:random/18': [planted] } });
  assert.notEqual(als.run(ctx, () => pg.randomBytes(18).toString('hex')), planted);
  assert.equal(als.run(ctx, () => bytes(18)), planted);
  // A driver that takes the `node:crypto` wrapper is still the caller.
  const wrapped = vm.runInThisContext('(f) => f(Buffer.alloc(18))',
    { filename: '/app/node_modules/pg/lib/x.js' }) as (f: typeof getRandomValues) => void;
  als.run(recorded, () => wrapped(getRandomValues));
  assert.deepEqual(Object.keys(recorded.rec.values), []);
});

test('op IDs are never served from or recorded to a tape', () => {
  const src = { uuid: ['11111111-2222-4333-8444-555555555555'], values: {
    'reproit:random/8': ['00'.repeat(8)], 'reproit:random/16': ['00'.repeat(16)] } };
  for (const ctx of [newCtx('op', 't'), replay(src)]) {
    for (const size of [8, 16]) assert.notEqual(als.run(ctx, () => newId(size)), '00'.repeat(size));
    assert.deepEqual([Object.keys(ctx.rec.values), ctx.rec.uuid, ctx.valueCursor.size],
      [[], [], 0]);
  }
});

test('the app cannot write or read a reserved name', async () => {
  const ctx = newCtx('op', 't');
  assert.equal(als.run(ctx, () => shim.recordValue('reproit:clock', () => 'live')), 'live');
  assert.deepEqual(Object.keys(ctx.rec.values), []);
  const planted = replay({ values: { 'reproit:random/4': ['00000000'] } });
  assert.equal(als.run(planted, () => shim.recordValue('reproit:random/4', () => 'live')), 'live');
  assert.equal(planted.valueCursor.size, 0);
  const edge = await import('../src/edge/ops.ts');
  await edge.initStorage();
  const op = edge.newOp('a', 't', undefined, []);
  edge.enter(op, () => edge.recordValue('reproit:clock', () => 'live'));
  edge.leave(op);
  assert.deepEqual(Object.keys(op.ticks.values), []);
});

test('outside an op every source is real', async () => {
  assert.equal(crypto.getRandomValues(new Uint8Array(8)).length, 8);
  assert.ok(randomInt(3) < 3);
  assert.ok(await new Promise<number>((r) => randomInt(3, (_e, v) => r(v))) < 3);
});

test('one op records at most 1 MiB of random bytes, and no queue gets a gap', () => {
  const ctx = newCtx('op', 't');
  const all = als.run(ctx, () => [...Array.from({ length: 257 }, () => bytes(4096)), bytes(8)]);
  assert.equal(new Set(all).size, 258); // the app always gets real bytes
  assert.deepEqual({ ...ctx.rec.values }, { 'reproit:random/4096': all.slice(0, 256) });
});
