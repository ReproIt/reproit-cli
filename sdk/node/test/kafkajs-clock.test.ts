// KafkaJS checks its request timeout outside the request, so it must read the real clock.
import assert from 'node:assert/strict';
import fs from 'node:fs';
import { createRequire } from 'node:module';
import os from 'node:os';
import path from 'node:path';
import { after, test } from 'node:test';
import vm from 'node:vm';
import { useFake } from './fake.ts';

const fake = await useFake({ mode: 'record' });
const shim = await import('../src/index.ts');
const { install } = await import('../src/core.ts');
const { als, newCtx } = await import('../src/context.ts');
install();

const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'reproit-kafkajs-'));
after(() => {
  fake.close();
  fs.rmSync(dir, { recursive: true, force: true });
});

type Read = (then?: () => unknown) => [number, number, unknown, Buffer];
const BODY = `(then) => [Date.now(), new Date().getTime(), then?.(),
  Buffer.from(crypto.getRandomValues(new Uint8Array(32)))]`;

/** A module of the package at `file`, whose function reads and then calls `then`. */
function moduleAt(file: string): Read {
  const full = path.join(dir, file);
  fs.mkdirSync(path.dirname(full), { recursive: true });
  fs.writeFileSync(full, `module.exports = ${BODY};\n`);
  return createRequire(full)(full) as Read;
}

const libraries: Read[] = [
  moduleAt('node_modules/kafkajs/src/a.js'),
  moduleAt('node_modules/.pnpm/kafkajs@2.2.4/node_modules/kafkajs/src/b.js'),
  vm.runInThisContext(BODY, { filename: 'C:\\app\\node_modules\\kafkajs\\src\\c.js' }) as Read,
];

const PAST = [1_000, 2_000, 3_000];
const BYTES = Buffer.alloc(32, 7);
const taped = { 'reproit:clock': ['app'], 'reproit:random/32': [BYTES.toString('hex')] };

test('record: KafkaJS takes no tick, and the app code that it calls does', () => {
  const ctx = newCtx('op', 't');
  for (const read of libraries) {
    const got = als.run(ctx, () => read(() => Date.now()));
    assert.equal(got[2], ctx.rec.clock.at(-1));
  }
  assert.equal(ctx.rec.clock.length, libraries.length);
  assert.deepEqual(Object.keys(ctx.rec.values), []);
});

test('replay of a capture with the marker: KafkaJS is real and takes nothing', () => {
  const values = { ...taped, 'reproit:real-kafkajs': ['real'] };
  for (const read of libraries) {
    const ctx = newCtx('op', 't', { clock: PAST, values });
    als.run(ctx, () => {
      const [now, built, app, bytes] = read(() => Date.now());
      assert.ok(now > 1_000_000 && built > 1_000_000);
      assert.equal(app, 1_000);
      assert.notDeepEqual(bytes, BYTES);
    });
    assert.equal(ctx.cursor.clock, 1);
  }
});

test('replay of an older capture: KafkaJS gets the real time and leaves the app its ticks', () => {
  for (const values of [taped, { 'reproit:random/32': taped['reproit:random/32'] }]) {
    const ctx = newCtx('op', 't', { clock: [1_000, 2_000, 3_000], values });
    als.run(ctx, () => {
      const [now, built, app, bytes] = libraries[0]!(() => Date.now());
      assert.ok(now > 1_000_000 && built > 1_000_000);
      // The two reads of KafkaJS took the two ticks before the one of the app.
      assert.equal(app, 3_000);
      assert.deepEqual(bytes, BYTES);
    });
  }
});

test('the end frame says that KafkaJS was kept out of the tape', async () => {
  const n = fake.of('end').length;
  await shim.runOp('job', {}, () => libraries[0]!());
  const { values } = (await fake.frame('end', n + 1)).ticks;
  assert.deepEqual(values, { 'reproit:real-kafkajs': ['real'] });
});

// The real client: `sentAt` is what its timer compares with the real time.
test('a request that KafkaJS sends in a replayed operation is not already timed out', () => {
  const require = createRequire(import.meta.url);
  const SocketRequest = require('kafkajs/src/network/requestQueue/socketRequest') as new (
    options: object) => { send(): void; sentAt: number };
  const request = new SocketRequest({
    entry: { apiName: 'Produce', apiKey: 0, apiVersion: 7, correlationId: 1, promise: {} },
    expectResponse: true, broker: 'b', clientId: 'c', requestTimeout: 5_000,
    instrumentationEmitter: null, send: () => {},
  });
  const before = Date.now();
  als.run(newCtx('op', 't', { clock: PAST, values: { 'reproit:clock': ['app'] } }),
    () => request.send());
  assert.ok(request.sentAt >= before, `sentAt ${request.sentAt}`);
});
