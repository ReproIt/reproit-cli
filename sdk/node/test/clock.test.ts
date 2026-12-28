// Loggers and drivers keep the real clock. The reads of the app keep their place in the tape.
import assert from 'node:assert/strict';
import { EventEmitter } from 'node:events';
import fs from 'node:fs';
import { createRequire } from 'node:module';
import os from 'node:os';
import path from 'node:path';
import { after, test } from 'node:test';
import { pathToFileURL } from 'node:url';
import vm from 'node:vm';
import { useFake } from './fake.ts';

const fake = await useFake({ mode: 'record' });
const shim = await import('../src/index.ts');
const { install } = await import('../src/core.ts');
const { als, newCtx } = await import('../src/context.ts');
install();

const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'reproit-caller-'));
after(() => {
  fake.close();
  fs.rmSync(dir, { recursive: true, force: true });
});

type Reads = () => unknown[];
const BODY = '() => [Date.now(), new Date().getTime(), Date()]';

/** A module at `file` whose `read` calls the three clock functions. */
async function moduleAt(file: string): Promise<Reads> {
  const full = path.join(dir, file);
  fs.mkdirSync(path.dirname(full), { recursive: true });
  const esm = file.endsWith('.mjs');
  fs.writeFileSync(full, `${esm ? 'export default' : 'module.exports ='} ${BODY};\n`);
  if (!esm) return createRequire(full)(full) as Reads;
  return ((await import(pathToFileURL(full).href)) as { default: Reads }).default;
}

const windows = vm.runInThisContext(BODY,
  { filename: 'C:\\app\\node_modules\\mysql2\\lib\\pool.js' }) as Reads;

const libraries: Reads[] = [windows, ...await Promise.all([
  'node_modules/pg-pool/index.js',
  'node_modules/pg/lib/deep/client.js',
  'node_modules/pino/lib/time.mjs',
  'node_modules/sequelize-pool/lib/Pool.js',
  'node_modules/@redis/client/dist/index.js',
  'node_modules/.pnpm/pg-pool@3.0.0_pg@8.0.0/node_modules/pg-pool/index.js',
].map(moduleAt))];

const apps: Reads[] = await Promise.all([
  'src/app.js',
  'node_modules/pg-helpers/index.js',
  'node_modules/redis_helpers/index.js',
  'node_modules/@other/pg/index.js',
  // The last package of the path counts, not one above it.
  'node_modules/pg/node_modules/leaf/index.js',
].map(moduleAt));

const own: Reads = () => [Date.now(), new Date().getTime(), Date()];

test('record: the app reads tick, loggers and drivers do not', () => {
  const ctx = newCtx('op', 't');
  const [first, second, text] = als.run(ctx, own) as [number, number, string];
  assert.deepEqual(ctx.rec.clock.slice(0, 2), [first, second]);
  assert.equal(text, new (Date as DateConstructor)(ctx.rec.clock[2]!).toString());
  for (const read of libraries) als.run(ctx, read);
  assert.equal(ctx.rec.clock.length, 3);
  for (const read of apps) als.run(ctx, read);
  assert.equal(ctx.rec.clock.length, 3 + 3 * apps.length);
});

test('a Node internal that calls the clock does not tick', () => {
  const ctx = newCtx('op', 't');
  const emitter = new EventEmitter().on('x', Date.now);
  als.run(ctx, () => emitter.emit('x'));
  assert.deepEqual(ctx.rec.clock, []);
});

const PAST = [1_000, 2_000, 3_000];
const pastText = new Date(3_000).toString();

test('replay of a marked tape: the app gets it, a library gets the real clock', () => {
  const ctx = newCtx('op', 't', { clock: PAST, values: { 'reproit:clock': ['app'] } });
  als.run(ctx, () => {
    for (const read of libraries) assert.ok((read()[0] as number) > 1_000_000);
    assert.equal(ctx.cursor.clock, 0);
    assert.deepEqual(own(), [1_000, 2_000, pastText]);
  });
});

test('replay of an older tape: every caller ticks as before, and Date() takes no tick', () => {
  const ctx = newCtx('op', 't', { clock: PAST });
  als.run(ctx, () => {
    assert.equal(libraries[0]!()[0], 1_000);
    assert.equal(ctx.cursor.clock, 2); // `Date.now()` and `new Date()`, never `Date()`
    assert.notEqual(Date(), pastText);
    assert.equal(Date.now(), 3_000);
  });
});

test('replay with no recorded clock: a library gets the real clock', () => {
  const ctx = newCtx('op', 't', { clock: [] });
  als.run(ctx, () => libraries.forEach((read) => read()));
  assert.equal(ctx.cursor.clock, 0);
});

test('outside an op the clock is real and nothing is kept', () => {
  const before = Date.now();
  const [now, built, text] = own() as [number, number, string];
  assert.ok(now >= before && built >= now);
  assert.equal(typeof text, 'string');
  assert.ok(new Date() instanceof Date);
  assert.equal(new Date(0).getTime(), 0);
});

test('the end frame has the marker only when it has a clock', async () => {
  const n = fake.of('end').length;
  await shim.runOp('job', {}, () => Date.now());
  await shim.runOp('job', {}, () => libraries[0]!());
  assert.deepEqual((await fake.frame('end', n + 1)).ticks.values, { 'reproit:clock': ['app'] });
  assert.ok(!('values' in (await fake.frame('end', n + 2)).ticks));
});

test('the tick limit leaves room for the marker', () => {
  const ctx = newCtx('op', 't');
  ctx.count = 99_998;
  als.run(ctx, () => [Date.now(), Date.now()]);
  assert.equal(ctx.rec.clock.length, 1);
});
