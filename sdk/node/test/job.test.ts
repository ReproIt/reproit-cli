import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import path from 'node:path';
import { after, test } from 'node:test';
import { root } from './project.ts';
import { useFake } from './fake.ts';

const fake = await useFake({ mode: 'record', capture: true });
const shim = await import('../src/index.ts');
after(() => fake.close());
/** `end` is sent without a wait, so a test first lets the ends of earlier ops arrive.
 *  Returns their number. */
const settled = async (): Promise<number> => {
  const n = fake.of('start').length + fake.of('skip').length;
  if (n) await fake.frame('end', n);
  return n;
};

test('a job sends its metadata as strings and its result', async () => {
  const n = fake.of('start').length;
  const job = shim.withReproitJob('mail', (p: { to: string }, meta) => ({
    to: p.to,
    id: meta['id'],
  }));
  assert.deepEqual(await job({ to: 'a' }, { id: 7, gone: null, none: undefined }), {
    to: 'a',
    id: '7',
  });
  assert.deepEqual(await shim.runJob('mail', { to: 'b' }), { to: 'b', id: undefined });
  const [start, end] = [await fake.frame('start', n + 1), await fake.frame('end', n + 1)];
  const req = {
    method: 'JOB',
    target: '/mail',
    headers: [['id', '7']],
    body: { text: '{"to":"a"}' },
  };
  assert.deepEqual(start.req, req);
  const response = { status: 200, headers: [], body: { text: '{"to":"a","id":"7"}' } };
  assert.deepEqual(end.outcome, { status: 200, error: null, response });
});

test('void is null, a failed or non-JSON result sends no response', async () => {
  const n = await settled();
  await shim.withReproitJob('void', () => {})(null);
  assert.equal(await shim.withReproitJob('big', () => 1n)(null), 1n);
  const failing = shim.withReproitJob('fail', () => {
    shim.assert(false, 'bad');
    throw new RangeError('x');
  });
  await assert.rejects(failing(null), RangeError);
  const [none, big, failed] = await Promise.all([1, 2, 3].map((i) => fake.frame('end', n + i)));
  assert.deepEqual(none!.outcome.response.body, { text: 'null' });
  assert.deepEqual([big!.outcome.status, big!.outcome.response], [200, undefined]);
  const { status, response, capture_reason, error } = failed!.outcome;
  assert.deepEqual(
    [status, response, capture_reason, error.kind],
    [500, undefined, 'bad', 'RangeError'],
  );
});

test('payload and metadata over 4 MiB together, and unknown names', async () => {
  const n = fake.of('start').length;
  const half = 'x'.repeat(2 * 1024 * 1024);
  const job = shim.withReproitJob('huge', (p: string) => p.length);
  assert.equal(await job(half, { half }), half.length);
  assert.equal(await shim.runOp('big', 10n, (p) => p + 1n), 11n);
  assert.equal(fake.of('start').length, n, 'it runs unrecorded');
  assert.deepEqual(fake.of('skip').map((f) => [f.target, f.reason]),
    [['/huge', 'too_large'], ['/big', 'unreadable']]);
  // The op around a job that cannot be recorded keeps its calls.
  const outer = shim.withReproitJob('outer', () => job(half, { half }));
  await outer(null);
  assert.equal(fake.of('skip').length, 2);
  await assert.rejects(shim.runJob('nope', null), /no job is registered as "nope"/);
  await shim.replayJobs();
});

test('concurrent jobs keep their own op', async () => {
  const n = fake.of('start').length;
  const job = shim.withReproitJob('sql', async (ms: number) => {
    await new Promise((r) => setTimeout(r, ms));
    return shim.tagSql('SELECT 1');
  });
  const tags = await Promise.all([20, 10, 0].map((ms) => job(ms)));
  const ops = fake
    .of('start')
    .slice(n)
    .map((s) => `/*reproit:${s.op}*/ SELECT 1`);
  assert.deepEqual([new Set(tags).size, tags.sort()], [3, ops.sort()]);
});

test('replayJobs runs the recorded job once and exits 0, also when it fails', async () => {
  const n = await settled();
  const saved = fake.opts;
  const child = async (
    body: string,
    job = 'mail',
  ): Promise<{ out: string; code: number | null }> => {
    const code = `import { replayJobs, withReproitJob } from ${JSON.stringify(path.join(root, 'src/index.ts'))};
      withReproitJob('mail', (p, meta) => { ${body} });
      await replayJobs();
      console.log('consumer');`;
    const env = {
      ...process.env,
      REPROIT_MODE: 'replay',
      REPROIT_REPLAY_JOB: job,
      REPROIT_REPLAY_OP: 'op-1',
    };
    const p = spawn(process.execPath, ['--input-type=module', '-e', code], {
      env,
      stdio: ['ignore', 'pipe', 'inherit'],
    });
    let out = '';
    p.stdout.on('data', (d) => (out += d));
    await new Promise((r) => p.once('close', r));
    return { out, code: p.exitCode };
  };
  fake.opts = { mode: 'replay', payload: { text: '{"n":42}' }, metadata: [['id', '7']] };
  try {
    const show = 'console.log(p.n, meta.id);';
    assert.deepEqual(await child(show), { out: '42 7\n', code: 0 });
    assert.deepEqual(await child(`${show} throw new Error('x')`), { out: '42 7\n', code: 0 });
    const ends = fake.of('end').slice(n);
    assert.deepEqual(
      ends.map((e) => [e.op, e.outcome.status]),
      [
        ['op-1', 200],
        ['op-1', 500],
      ],
    );
    assert.deepEqual(await child(show, 'other'), { out: 'consumer\n', code: 0 });
    fake.opts = { mode: 'replay', startError: true };
    assert.deepEqual(await child(show), { out: '', code: 1 });
  } finally {
    fake.opts = saved;
  }
});
