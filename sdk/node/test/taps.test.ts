// The in-process Postgres tap keeps only what a capture needs. A bad key and a failed upload say so.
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
const { withEdgeReproit } = await import('../src/edge/index.ts');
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

test('an op that uses a connection whose recording stopped is lost, and the reason shows', (t) => {
  const warn = t.mock.method(console, 'warn', () => {});
  const [tap, first, later] = [new PgTap(), newTestOp(), newTestOp('bbbb')];
  enter(first, () => tap.sent(serialize.query('/*reproit:aaaa*/ SELECT 1')));
  tap.received(frame('G')); // COPY stops the recording.
  leave(first);
  enter(later, () => tap.sent(serialize.query('/*reproit:bbbb*/ SELECT 2')));
  leave(later);
  assert.deepEqual([first.lost, later.lost], [true, true]);
  assert.deepEqual(warn.mock.calls.map((c) => c.arguments[0]), ['reproit: capture dropped: a Postgres ' +
    'connection can no longer be recorded (COPY is not recorded). Run this service under "reproit proxy".']);
});

const context = { getRemainingTimeInMillis: () => 30_000 };
const fail = withLambda(async () => { throw new Error('boom'); }, { cooldownSecs: 0 });

test('a bad capture key warns once in the process, and a final newline does not turn capture off', async (t) => {
  const lines: string[] = [];
  t.mock.method(console, 'warn', (line: string) => { lines.push(line); throw new Error('console is broken'); });
  const saved = { ...process.env };
  const edge = withEdgeReproit(async () => new Response('x', { status: 500 }), { cooldownSecs: 0 });
  const waits: Promise<unknown>[] = [];
  const run = async (env: Record<string, string | undefined>): Promise<void> => {
    const ctx = { waitUntil: (p: Promise<unknown>) => void waits.push(p) };
    assert.equal((await edge(new Request('http://w.local/x'), env, ctx)).status, 500);
    await Promise.all(waits.splice(0));
  };
  try {
    // Replay and `reproit proxy` need no key.
    await run({ REPROIT_MODE: 'replay' });
    await run({ REPROIT_CONTROL: '127.0.0.1:1' });
    assert.deepEqual(lines, []);
    for (const key of [undefined, 'sk-not-hex', 'ab']) await run({ ...saved, REPROIT_KEY: key });
    delete process.env['REPROIT_KEY'];
    await assert.rejects(withLambda(async () => { throw new Error('boom'); })({}, context), /boom/);
    assert.deepEqual(lines, ['reproit: capture is OFF: REPROIT_KEY is missing or is not 64 hex ' +
      'characters. Copy it from .reproit/local.key.']);
    cloud.steps.length = 0;
    const env = Object.fromEntries(['REPROIT_KEY', 'REPROIT_API_KEY', 'REPROIT_CLOUD_URL']
      .map((k) => [k, ` ${saved[k]}\n`]));
    await run(env);
    Object.assign(process.env, env);
    await assert.rejects(withLambda(async () => { throw new Error('boom'); }, { cooldownSecs: 0 })({}, context), /boom/);
    assert.deepEqual(cloud.steps, ['upload-url', 'PUT', 'metadata', 'upload-url', 'PUT', 'metadata']);
    assert.equal(lines.length, 1);
  } finally {
    Object.assign(process.env, saved);
  }
});

test('a refused upload says why once, and follows no redirect', async (t) => {
  const lines: string[] = [];
  t.mock.method(console, 'warn', (line: string) => lines.push(line));
  const now = performance.now.bind(performance);
  let later = 0;
  t.mock.method(performance, 'now', () => now() + later);
  const followed: string[] = [];
  const other = http.createServer((q, s) => { followed.push(q.url!); s.end('{}'); });
  const location = `http://127.0.0.1:${await listen(other)}/elsewhere`;
  try {
    const settings = `${cloud.url}/app/settings`;
    const invalid = `REPROIT_API_KEY is invalid or revoked (401). Create a new key at ${settings}.`;
    const unpaid = 'this org has no Team subscription (402), so captures are not uploaded. ' +
      `Subscribe at ${settings}.`;
    const scope = 'a ci key cannot upload captures (403). Use an ingest key in production.';
    const at = (step: string, status: number): string => `capture upload failed at ${step} (HTTP ${status})`;
    const cases: [string, number, string][] = [['upload-url', 401, invalid], ['upload-url', 402, unpaid],
      ['upload-url', 403, scope], ['metadata', 401, invalid], ['metadata', 402, unpaid], ['metadata', 403, scope],
      ['upload-url', 307, at('upload-url', 307)], ['PUT', 401, at('PUT', 401)], ['PUT', 403, at('PUT', 403)],
      ['PUT', 500, at('PUT', 500)]];
    const slashed = withLambda(async () => { throw new Error('boom'); },
      { cooldownSecs: 0, cloudUrl: `${cloud.url}/` });
    for (const [step, status, line] of cases) {
      later += 61_000;
      lines.length = 0;
      cloud.answers = { [step]: [status, { location }] };
      for (let i = 0; i < 2; i++) await assert.rejects(slashed({}, context), /boom/);
      assert.deepEqual(lines, [`reproit: ${line}`]);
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
