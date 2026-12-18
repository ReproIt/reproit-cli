import assert from 'node:assert/strict';
import { after, test } from 'node:test';
import { useFake } from './fake.ts';

const fake = await useFake({ mode: 'record' });
const shim = await import('../src/index.ts');
const { als, newCtx } = await import('../src/context.ts');
after(() => fake.close());

test('recordValue outside an op only calls fn and sends nothing', () => {
  const n = fake.frames.length;
  assert.equal(shim.recordValue('flags', () => 7), 7);
  assert.equal(fake.frames.length, n);
});

test('record sends the values in the end frame, in read order', async () => {
  const n = fake.of('end').length;
  const out = await shim.runOp('job', {}, () => {
    const a = shim.recordValue('cache', () => null);
    const b = shim.recordValue('cache', () => 'ada');
    const c = shim.recordValue('flags', () => ({ beta: true }));
    return [a, b, c];
  });
  assert.deepEqual(out, [null, 'ada', { beta: true }]);
  const end = await fake.frame('end', n + 1);
  assert.deepEqual(end.ticks.values, { cache: [null, 'ada'], flags: [{ beta: true }] });
});

test('values is left out of end when nothing was read', async () => {
  const n = fake.of('end').length;
  await shim.runOp('job', {}, () => 1);
  assert.ok(!('values' in (await fake.frame('end', n + 1)).ticks));
});

test('a result that does not serialize records null and keeps the order', async () => {
  const n = fake.of('end').length;
  const loop: Record<string, unknown> = {};
  loop['self'] = loop;
  await shim.runOp('job', {}, () => {
    shim.recordValue('x', () => undefined);
    shim.recordValue('x', () => 10n);
    shim.recordValue('x', () => loop);
    shim.recordValue('x', () => 3);
  });
  assert.deepEqual((await fake.frame('end', n + 1)).ticks.values, { x: [null, null, null, 3] });
});

test('a bad name is never recorded but fn still runs', async () => {
  const n = fake.of('end').length;
  const seen: number[] = [];
  await shim.runOp('job', {}, () => {
    for (const name of ['', 'a'.repeat(257), 'line\nbreak', 'nul\u0000']) {
      seen.push(shim.recordValue(name, () => 1));
    }
    shim.recordValue('a'.repeat(256), () => 2);
  });
  assert.deepEqual(seen, [1, 1, 1, 1]);
  assert.deepEqual((await fake.frame('end', n + 1)).ticks.values, { ['a'.repeat(256)]: [2] });
});

test('an async fn records the resolved value, and replay serves it', async () => {
  const ctx = newCtx('op-a', 't-a');
  const got = await als.run(ctx, () => shim.recordValue('user', async () => ({ name: 'ada' })));
  assert.deepEqual(got, { name: 'ada' });
  const sent = JSON.parse(JSON.stringify(ctx.rec.values)) as Record<string, unknown[]>;
  assert.deepEqual(sent, { user: [{ name: 'ada' }] });
  const replay = newCtx('op-b', 't-b', { values: sent });
  const live = async (): Promise<unknown> => assert.fail('fn must not run on replay');
  assert.deepEqual(await als.run(replay, () => shim.recordValue('user', live)), { name: 'ada' });
});

test('reads keep call order, and a failed or unsettled read and the ones after it are cut',
  async () => {
    const n = fake.of('end').length;
    const boom = new Error('sync');
    await shim.runOp('job', {}, async () => {
      let late: (v: unknown) => void = () => {};
      const slow = shim.recordValue('k', () => new Promise((r) => { late = r; }));
      const bad = shim.recordValue('k', async () => { throw new Error('down'); });
      const fast = shim.recordValue('k', async () => null);
      await assert.rejects(bad);
      assert.equal(await fast, null);
      late('slow');
      assert.equal(await slow, 'slow');
      assert.throws(() => shim.recordValue('s', () => { throw boom; }), (e) => e === boom);
      shim.recordValue('s', () => 2);
      shim.recordValue('u', () => 1);
      void shim.recordValue('u', () => new Promise(() => {}));
      shim.recordValue('u', () => 3);
    });
    const sent = (await fake.frame('end', n + 1)).ticks.values as Record<string, unknown[]>;
    assert.deepEqual(sent, { k: ['slow'], u: [1] });
    const replay = newCtx('op-r', 't-r', { values: sent });
    const got = als.run(replay, () => ['k', 'k', 'k', 's', 's', 'u', 'u']
      .map((name) => shim.recordValue(name, () => `live ${name}`)));
    assert.deepEqual(got, ['slow', 'live k', 'live k', 'live s', 'live s', 1, 'live u']);
  });
