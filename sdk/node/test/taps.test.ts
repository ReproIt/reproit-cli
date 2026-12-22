// The in-process Postgres tap keeps only what a capture needs, and a failed upload says so.
import assert from 'node:assert/strict';
import http from 'node:http';
import { createRequire } from 'node:module';
import { after, test } from 'node:test';
import { type Json, fakeCloud, listen } from './fake.ts';

const cloud = await fakeCloud('reproit_live_test');
Object.assign(process.env, { REPROIT_KEY: 'ab'.repeat(32), REPROIT_API_KEY: 'reproit_live_test',
  REPROIT_CLOUD_URL: cloud.url });
const { withLambda } = await import('../src/serverless/index.ts');
const { PgTap } = await import('../src/serverless/pg-wire.ts');
const { enter, initStorage, leave, newOp } = await import('../src/edge/ops.ts');
const { MAX_BODY_BYTES, bodyBytes } = await import('../src/edge/capsule.ts');
const require = createRequire(createRequire(import.meta.url).resolve('pg'));
const { serialize } = require('pg-protocol') as Json;
after(() => cloud.close());
await initStorage();

const frame = (tag: string, body = Buffer.alloc(0)): Buffer => {
  const head = Buffer.alloc(5);
  head.write(tag);
  head.writeInt32BE(body.length + 4, 1);
  return Buffer.concat([head, body]);
};
const DONE = Buffer.concat([frame('C', Buffer.from('SELECT 1\0')), frame('Z', Buffer.from('I'))]);
const row = (bytes: number): Buffer => frame('D', Buffer.alloc(bytes, 7));
const newTestOp = (id = 'aaaa') => newOp(id, 't', undefined, []);
const wires = (o: ReturnType<typeof newTestOp>): number[] => o.effects.map((e) => {
  const reply = e!.reply as { postgres: { wire: Parameters<typeof bodyBytes>[0] } };
  return bodyBytes(reply.postgres.wire).length;
});
/** The bytes of replies that the tap holds. */
function retained(tap: object): number {
  const sum = (v: unknown): number => Buffer.isBuffer(v) ? v.length
    : Array.isArray(v) ? v.reduce((n: number, x) => n + sum(x), 0) : 0;
  const t = tap as Json;
  return sum(t['reply']) + sum(t['part']) + sum(t['head']) + sum(t['rest']) + sum(t['held']?.reply);
}
/** Feeds `bytes` in pieces and returns the most that the tap held after any of them. */
function feed(tap: InstanceType<typeof PgTap>, bytes: Buffer, size = 65_536): number {
  let most = 0;
  for (let at = 0; at < bytes.length; at += size) {
    tap.received(bytes.subarray(at, at + size));
    most = Math.max(most, retained(tap));
  }
  return most;
}

test('a query with no recording buffers nothing, also when a recording starts inside it', () => {
  const [tap, op] = [new PgTap(), newTestOp()];
  tap.sent(serialize.query('SELECT big'));
  const big = Buffer.concat([row(3 * MAX_BODY_BYTES), DONE]);
  const first = feed(tap, big.subarray(0, MAX_BODY_BYTES));
  assert.ok(first <= 5, 'a part of an unrecorded reply was kept');
  enter(op, () => tap.sent(serialize.query('/*reproit:aaaa*/ SELECT 1')));
  assert.ok(feed(tap, big.subarray(MAX_BODY_BYTES)) <= 11);
  feed(tap, Buffer.concat([row(10), DONE]));
  leave(op);
  assert.deepEqual([wires(op), op.lost], [[15 + DONE.length], false]);
});

test('a reply past the body limit is released, and the next query is still recorded', () => {
  const [tap, op] = [new PgTap(), newTestOp()];
  enter(op, () => tap.sent(serialize.query('/*reproit:aaaa*/ SELECT many')));
  leave(op); // The query ends after its recording.
  const many = Buffer.concat(Array.from({ length: 80 }, () => row(65_536)));
  assert.ok(feed(tap, many, 10_000) <= MAX_BODY_BYTES + 10, 'rows past the limit were kept');
  assert.equal(retained(tap), 0);
  feed(tap, DONE);
  assert.deepEqual([retained(tap), op.lost, op.effects], [0, true, [undefined]]);
  const next = newTestOp('bbbb');
  enter(next, () => tap.sent(serialize.query('/*reproit:bbbb*/ SELECT 1')));
  leave(next);
  assert.ok(feed(tap, Buffer.concat([row(10), DONE]), 1) <= 20 + DONE.length);
  assert.deepEqual([wires(next), next.lost], [[15 + DONE.length], false]);
});

test('one large message in small pieces takes linear time', () => {
  const [tap, op] = [new PgTap(), newTestOp()];
  enter(op, () => tap.sent(serialize.query('/*reproit:aaaa*/ SELECT big')));
  leave(op);
  const start = performance.now();
  const bytes = Buffer.concat([row(MAX_BODY_BYTES - 100), DONE]);
  for (let at = 0; at < bytes.length; at += 128) tap.received(bytes.subarray(at, at + 128));
  assert.ok(performance.now() - start < 2_000);
  assert.deepEqual(wires(op), [MAX_BODY_BYTES - 95 + DONE.length]);
});

test('an op that uses a connection whose recording stopped is lost', () => {
  const [tap, first, later] = [new PgTap(), newTestOp(), newTestOp('bbbb')];
  enter(first, () => tap.sent(serialize.query('/*reproit:aaaa*/ SELECT 1')));
  tap.received(frame('G')); // COPY stops the recording.
  leave(first);
  enter(later, () => tap.sent(serialize.query('/*reproit:bbbb*/ SELECT 2')));
  leave(later);
  assert.deepEqual([first.lost, later.lost], [true, true]);
});

const context = { getRemainingTimeInMillis: () => 30_000 };
const fail = withLambda(async () => { throw new Error('boom'); }, { cooldownSecs: 0 });

test('a refused upload prints the step and status once, and follows no redirect', async (t) => {
  const lines: string[] = [];
  t.mock.method(console, 'warn', (line: string) => lines.push(line));
  const now = performance.now.bind(performance);
  let later = 0;
  t.mock.method(performance, 'now', () => now() + later);
  const followed: string[] = [];
  const other = http.createServer((q, s) => { followed.push(q.url!); s.end('{}'); });
  const location = `http://127.0.0.1:${await listen(other)}/elsewhere`;
  try {
    const cases: [string, number][] = [['upload-url', 401], ['upload-url', 402],
      ['upload-url', 403], ['upload-url', 307], ['PUT', 500], ['metadata', 402]];
    for (const [step, status] of cases) {
      later += 61_000;
      lines.length = 0;
      cloud.answers = { [step]: [status, { location }] };
      for (let i = 0; i < 2; i++) await assert.rejects(fail({}, context), /boom/);
      assert.deepEqual(lines, [`reproit: capture upload failed at ${step} (HTTP ${status})`]);
    }
    assert.deepEqual(followed, [], 'the upload followed a redirect');
  } finally {
    other.close();
    cloud.answers = {};
  }
});

test('a 409 means that Cloud has the capture: no PUT, no metadata, and no warning', async (t) => {
  const warn = t.mock.method(console, 'warn', () => {});
  const all = ['upload-url', 'PUT', 'metadata'];
  for (const [step, steps] of [['upload-url', ['upload-url']], ['metadata', all]] as const) {
    cloud.answers = { [step]: [409] };
    cloud.steps.length = 0;
    await assert.rejects(fail({}, context), /boom/);
    assert.deepEqual(cloud.steps, steps);
  }
  cloud.answers = {};
  assert.equal(warn.mock.callCount(), 0);
});
