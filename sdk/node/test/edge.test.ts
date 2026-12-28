import assert from 'node:assert/strict';
import fs from 'node:fs';
import http from 'node:http';
import path from 'node:path';
import { after, test } from 'node:test';
import { xchacha20poly1305 } from '@noble/ciphers/chacha.js';
import { type Capture, validCapture } from '../src/edge/capsule.ts';
import { assert as edgeAssert, captureNow, initStorage, recordValue, verifyAuth, withEdgeReproit } from '../src/edge/index.ts';
import { fakeCloud, listen } from './fake.ts';

type Json = Record<string, any>;
const KEY = 'ab'.repeat(32);
const SECRETS = ['sk_live_edgeHeaderSecret0001', 'edge-body-secret-0002', 'edge-query-secret-0003', 'sid=edgeCookieSecret0004',
  'edge-claim-secret-0005', 'sk_live_edgeClaimNote0006'];

const cloud = await fakeCloud('reproit_live_testkey');
const { blobs, metas } = cloud;
const mock = http.createServer((_q, r) => r.setHeader('set-cookie', 'sid=edgeCookieSecret0004; Path=/').end('{"rate":1.5}'));
const mockUrl = `http://127.0.0.1:${await listen(mock)}`;
after(() => { cloud.close(); mock.close(); });

const d1 = {
  prepare: (sql: string) => {
    const s = { bind: () => s, all: async () => ({ results: [{ id: 1, sql }], success: true }), first: async () => null,
      run: async () => ({ success: true }), raw: async () => [] };
    return s;
  },
  batch: async () => [], exec: async () => ({}),
};
const env = { REPROIT_KEY: KEY, REPROIT_API_KEY: 'reproit_live_testkey', REPROIT_CLOUD_URL: cloud.url, DB: d1 };
const waits: Promise<unknown>[] = [];
const ctx = { waitUntil: (p: Promise<unknown>) => void waits.push(p) };
const drain = async (): Promise<void> => void (await Promise.all(waits.splice(0)));
const open = (blob: Buffer): Json => {
  assert.equal(blob.subarray(0, 5).toString(), 'RPIT1');
  const plain = xchacha20poly1305(Buffer.from(KEY, 'hex'), blob.subarray(5, 29)).decrypt(blob.subarray(29));
  return JSON.parse(Buffer.from(plain).toString()) as Json;
};
const call = (h: (req: Request, env: any, ctx: any) => Response | Promise<Response>, pathAndQuery: string, body: Json = {}, headers: Json = {}): Promise<Response> =>
  Promise.resolve(h(new Request(`http://worker.local${pathAndQuery}`, { method: 'POST', body: JSON.stringify(body),
    headers: { authorization: `Bearer ${SECRETS[0]}`, cookie: SECRETS[3]!, 'content-type': 'application/json', ...headers } }), env, ctx));

const checkout = withEdgeReproit<typeof env>(async (req, e) => {
  const order = (await req.json()) as Json;
  const [now, rnd, id] = [Date.now(), Math.random(), crypto.randomUUID()];
  const flag = recordValue('flags', () => ({ beta: true }));
  const claims = await verifyAuth('tok', async () => ({ sub: 'user-1', refresh_token: SECRETS[4]!, note: `key ${SECRETS[5]}` }));
  const rate = (await (await fetch(`${mockUrl}/rates?token=${SECRETS[2]}`, { headers: { authorization: `Bearer ${SECRETS[0]}` } })).json()) as Json;
  const rows = await (e.DB.prepare('SELECT id FROM orders WHERE id = ?') as any).bind(order.id).all();
  if (order.assert) edgeAssert(false, 'total is negative');
  if (order.capture) captureNow('silent failure');
  if (order.throws) throw new TypeError('no coupon');
  const status = order.fail ? 500 : 200;
  return Response.json({ now, rnd, id, flag, claims, rate, rows }, { status });
}, { service: 'shop', cooldownSecs: 0 });

const fail = { fail: true, id: 7, password: SECRETS[1] };
const stored = async (): Promise<Json> => {
  await drain();
  assert.equal(blobs.size, 1);
  const [id, blob] = [...blobs][0]!;
  const cap = open(blob);
  assert.equal(cap.id, id);
  return cap;
};
const reset = (): void => { blobs.clear(); metas.length = 0; };

test('a 500 is sealed as RPIT1, redacted, and uploaded with its ticks, values, and calls', async () => {
  reset();
  const res = await call(checkout, '/checkout?token=' + SECRETS[2], fail);
  assert.equal(res.status, 500);
  assert.equal(((await res.json()) as Json).claims.sub, 'user-1');
  const cap = await stored();
  assert.equal(cap.format, 1);
  assert.equal(cap.service, 'shop');
  assert.equal(cap.timezone, Intl.DateTimeFormat().resolvedOptions().timeZone);
  assert.equal(cap.outcome.status, 500);
  assert.equal(cap.request.method, 'POST');
  assert.equal(cap.ticks.clock.length, 1);
  assert.equal(cap.ticks.rand.length, 1);
  assert.match(cap.ticks.uuid[0], /^[0-9a-f-]{36}$/);
  assert.deepEqual(cap.ticks.values.flags, [{ beta: true }]);
  const [claims] = cap.ticks.auth;
  assert.equal(claims.sub, 'user-1');
  // The app compares its claims, so a value that only its name marks stays there.
  assert.equal(claims.refresh_token, 'edge-claim-secret-0005');
  assert.match(claims.note, /^key tok_[0-9a-f]{16}$/);
  assert.equal(cap.effects.length, 1);
  assert.match(cap.effects[0].key, /^http:get:[0-9a-f]{12}$/);
  assert.match(cap.effects[0].call.http.url, /^http:\/\/127\.0\.0\.1:\d+\/rates\?token=tok_[0-9a-f]{16}$/);
  const d1Name = Object.keys(cap.ticks.values).find((n) => n.startsWith('d1:DB:all:select:'));
  assert.ok(d1Name, 'the D1 query is a recorded value');
  const text = JSON.stringify({ ...cap, ticks: { ...cap.ticks, auth: [] } });
  for (const secret of SECRETS) assert.ok(!text.includes(secret), `leaked ${secret}`);
  assert.ok(!JSON.stringify(metas).includes('edge-'));
  assert.deepEqual(metas.map((m) => [m.id, m.http_status, m.route, m.service, m.kind]), [[cap.id, 500, 'POST /checkout', 'shop', 'failure']]);
});

test('a thrown error is rethrown and captured, a failed assert and captureNow capture a 200', async () => {
  reset();
  await assert.rejects(call(checkout, '/checkout', { throws: true }), TypeError);
  assert.deepEqual((await stored()).outcome.error.kind, 'TypeError');
  reset();
  assert.equal((await call(checkout, '/checkout', { assert: true })).status, 200);
  assert.equal((await stored()).outcome.capture_reason, 'total is negative');
  reset();
  await call(checkout, '/checkout', { capture: true });
  assert.equal((await stored()).outcome.capture_reason, 'silent failure');
  reset();
  await call(checkout, '/checkout', { id: 1 });
  await drain();
  assert.equal(blobs.size, 0, 'a clean 200 uploads nothing');
});

test('it fails open: a down Cloud, no key, and a bad key never change the response', async () => {
  reset();
  cloud.refuse = true;
  assert.equal((await call(checkout, '/checkout', fail)).status, 500);
  await drain();
  cloud.refuse = false;
  for (const bad of [{ ...env, REPROIT_KEY: undefined }, { ...env, REPROIT_KEY: 'zz' }, { ...env, REPROIT_API_KEY: undefined }]) {
    const h = withEdgeReproit(async () => new Response('x', { status: 500 }));
    assert.equal((await h(new Request('http://w.local/x'), bad as any, ctx)).status, 500);
  }
  await drain();
  assert.equal(blobs.size, 0);
});

test('a fetch that gets no reply reaches the app as it is and drops the capture', async () => {
  reset();
  const down = http.createServer();
  const url = `http://127.0.0.1:${await listen(down)}/`;
  await new Promise((r) => down.close(r));
  const h = withEdgeReproit<typeof env>(async () => {
    const failed = await fetch(url).then(() => 'answered', (err: Error) => err.constructor.name);
    return new Response(failed, { status: 500 });
  }, { cooldownSecs: 0 });
  assert.equal(await (await h(new Request('http://w.local/down'), env, ctx)).text(), 'TypeError');
  await drain();
  assert.equal(blobs.size, 0, 'replay has no reply for the call, so the capture would diverge');
});

test('globals are restored after the request, and the cooldown keeps one capture per shape', async () => {
  const [now, random, fetchFn, uuid] = [Date.now, Math.random, globalThis.fetch, crypto.randomUUID];
  reset();
  const once = withEdgeReproit<typeof env>(async () => new Response('x', { status: 500 }), { cooldownSecs: 60 });
  for (let i = 0; i < 3; i++) await once(new Request(`http://w.local/orders/${i}`), env, ctx);
  await drain();
  assert.equal(blobs.size, 1);
  assert.deepEqual([Date.now, Math.random, globalThis.fetch, crypto.randomUUID], [now, random, fetchFn, uuid]);
});

test('concurrent requests keep their own ticks, and overlap without isolation drops the captures', async () => {
  const slow = withEdgeReproit<typeof env>(async (req) => {
    const n = Number(new URL(req.url).searchParams.get('n'));
    await new Promise((r) => setTimeout(r, 20 - n * 5));
    recordValue('n', () => n);
    return new Response('x', { status: 500 });
  }, { cooldownSecs: 0 });
  reset();
  await Promise.all([1, 2, 3].map((n) => slow(new Request(`http://w.local/c?n=${n}`), env, ctx)));
  await drain();
  assert.deepEqual([...blobs.values()].map((b) => open(b).ticks.values.n[0]).sort(), [1, 2, 3]);
  reset();
  await initStorage('none');
  await Promise.all([1, 2].map((n) => slow(new Request(`http://w.local/c?n=${n}`), env, ctx)));
  await drain();
  assert.equal(blobs.size, 0, 'overlapping ops are ambiguous without AsyncLocalStorage');
  await slow(new Request('http://w.local/c?n=1'), env, ctx);
  await drain();
  assert.equal(blobs.size, 1, 'a request that does not overlap is captured');
});

test('a service that is empty or over 64 UTF-8 bytes is never sealed, as Capture::validate', async () => {
  for (const [service, uploads] of [['a'.repeat(65), 0], ['\u00e9'.repeat(33), 0], ['a'.repeat(64), 1]] as const) {
    reset();
    const h = withEdgeReproit<typeof env>(async () => new Response('x', { status: 500 }), { service, cooldownSecs: 0 });
    await h(new Request('http://w.local/s'), env, ctx);
    await drain();
    assert.equal(blobs.size, uploads, `service of ${service.length} characters`);
  }
  const cap = (await stored()) as Capture;
  assert.ok(validCapture(cap));
  assert.ok(!validCapture({ ...cap, service: '' }));
});

test('without crypto.randomUUID at load, the edge leaves it alone instead of calling itself', async () => {
  const own = Object.getOwnPropertyDescriptor(globalThis.crypto, 'randomUUID');
  Object.defineProperty(globalThis.crypto, 'randomUUID', { value: undefined, configurable: true, writable: true });
  try {
    // A query gives a fresh module, which reads crypto.randomUUID again at load.
    const fresh = '../src/edge/ops.ts?no-uuid';
    const ops = (await import(fresh)) as typeof import('../src/edge/ops.ts');
    await ops.initStorage();
    const op = ops.newOp('a', 'b', undefined, []);
    const seen = ops.enter(op, () => typeof crypto.randomUUID);
    ops.leave(op);
    assert.equal(seen, 'undefined');
    assert.deepEqual(op.ticks.uuid, []);
  } finally {
    if (own) Object.defineProperty(globalThis.crypto, 'randomUUID', own);
    else delete (globalThis.crypto as { randomUUID?: unknown }).randomUUID;
  }
});

test('the edge entry imports no Node module and uses no Node global', () => {
  const dir = path.join(import.meta.dirname, '../src/edge');
  for (const file of [...fs.readdirSync(dir), '../hooks.ts']) {
    const code = fs.readFileSync(path.join(dir, file), 'utf8').split('\n').filter((l) => !l.trimStart().startsWith('//')).join('\n');
    assert.ok(!/from 'node:|require\(/.test(code), `${file} imports a Node module`);
    assert.ok(!/\bBuffer\b|\bprocess\./.test(code), `${file} uses a Node global`);
  }
});
