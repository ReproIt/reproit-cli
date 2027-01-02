// With the permission of the engine, a handler does not wait for the reply to its `start`.
import assert from 'node:assert/strict';
import { after, test } from 'node:test';
import { FakeControl, type FakeOpts, type Json, useFake } from './fake.ts';

const fake = await useFake({ mode: 'record', noWait: true });
const shim = await import('../src/index.ts');
const { Control } = await import('../src/control.ts');
after(() => fake.close());

const sleep = (ms: number): Promise<void> => new Promise((r) => setTimeout(r, ms));
const fields = (frames: Json[]): unknown[] =>
  frames.map((f) => ('no_wait' in f ? f.no_wait : 'none'));

/** A control with its own fake engine. `ask` starts an op with a budget of `ms`. */
async function engine(opts: FakeOpts, ms = 200, replay = false) {
  const own = new FakeControl(opts);
  const ctl = new Control('127.0.0.1', Number((await own.listen()).split(':')[1]), replay);
  let n = 0;
  const ask = (body = '') =>
    ctl.start(() => ({ t: 'start', op: `op-${++n}`, req: { target: '/', body } }), ms);
  /** Resolves when the shim has all replies to the frames that it sent before. */
  const drained = () => ctl.call({ t: 'end', op: 'none' }, 1_000);
  return { own, ask, drained };
}

test('with the permission, a handler runs while the start reply is held back', async () => {
  const web = shim.withReproit(async () => new Response('ok'));
  const get = async (): Promise<string> => (await web(new Request('http://a.local/x'))).text();
  await get();
  await fake.frame('end', 1);
  fake.opts.silent = ['start'];
  assert.equal(await get(), 'ok');
  assert.equal(await shim.runOp('mail', 1, (n) => n), 1);
  await fake.frame('end', 3);
  const frames = fake.frames.filter((f) => f.t === 'start' || f.t === 'end');
  assert.deepEqual(frames.map((f) => f.t), ['start', 'end', 'start', 'end', 'start', 'end']);
  assert.deepEqual(fields(fake.of('start')), ['none', true, true]);
  assert.deepEqual(fake.of('start').map((s) => s.op), fake.of('end').map((e) => e.op));
});

test('a reply without no_wait takes the permission back', async () => {
  const opts: FakeOpts = { mode: 'record', noWait: true, startDelayMs: 50 };
  const { own, ask, drained } = await engine(opts, 2_000);
  try {
    await ask();
    own.opts.noWait = false;
    await ask(); // Runs at once, and its reply has no `no_wait`.
    assert.equal(own.of('start').length, 1, 'the frame is queued, not read yet');
    await sleep(100);
    await drained();
    for (let i = 0; i < 2; i++) {
      const began = performance.now();
      assert.equal((await ask())?.t, 'ok');
      assert.ok(performance.now() - began > 40, 'the op waits');
    }
    assert.deepEqual(fields(own.of('start')), ['none', true, false, false]);
  } finally {
    own.close();
  }
});

test('an error reply keeps the permission, and a skip never has the field and waits', async () => {
  const { own, ask, drained } = await engine({ mode: 'record', noWait: true }, 2_000);
  try {
    await ask();
    own.opts.startError = true;
    await ask();
    await drained();
    own.opts.startError = false;
    await ask();
    own.opts.silent = ['skip'];
    const huge = ask('x'.repeat(8 * 1024 * 1024));
    const first = Promise.race([huge.then(() => 'done'), sleep(300).then(() => 'waits')]);
    assert.equal(await first, 'waits');
    assert.deepEqual(fields(own.of('start')), ['none', true, true]);
    assert.deepEqual(fields(own.of('skip')), ['none']);
    assert.equal(await huge, null);
  } finally {
    own.close();
  }
});

test('a silent engine: after the lease the next handler waits, and the breaker trips', async () => {
  const { own, ask } = await engine({ mode: 'record', noWait: true });
  try {
    await ask();
    own.opts.silent = ['start'];
    await sleep(1_050);
    const began = performance.now();
    assert.equal(await ask(), null);
    assert.ok(performance.now() - began > 150, 'the op waited');
    assert.equal(await ask(), null);
    assert.equal(own.of('start').length, 2, 'the breaker is open');
  } finally {
    own.close();
  }
});

test('an unwaited start with no reply in time trips the breaker', async () => {
  const { own, ask } = await engine({ mode: 'record', noWait: true });
  try {
    await ask();
    own.opts.silent = ['start'];
    assert.equal((await ask())?.t, 'ok');
    await sleep(250); // Past the timeout of 200 ms, and inside the lease.
    assert.equal(await ask(), null);
    assert.equal(own.of('start').length, 2);
  } finally {
    own.close();
  }
});

test('replay, and the first start of a connection, have no field and wait', async () => {
  const replay = await engine({ mode: 'replay', noWait: true }, 2_000, true);
  const record = await engine({ mode: 'record' }, 2_000);
  try {
    for (const { own, ask } of [replay, record]) {
      await ask();
      await ask();
      assert.deepEqual(fields(own.of('start')), ['none', 'none']);
    }
  } finally {
    replay.own.close();
    record.own.close();
  }
});
