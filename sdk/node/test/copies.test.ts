// A bundler such as Next.js can load the SDK twice in one process: `instrumentation.ts` and the
// routes each get a copy. All copies must act as one.
import assert from 'node:assert/strict';
import fs from 'node:fs';
import http from 'node:http';
import os from 'node:os';
import path from 'node:path';
import { after, test } from 'node:test';
import { setTimeout as sleep } from 'node:timers/promises';
import { xchacha20poly1305 } from '@noble/ciphers/chacha.js';
import { fakeCloud, listen, useFake, type Json } from './fake.ts';

const fake = await useFake({ mode: 'record' });
const root = path.resolve(import.meta.dirname, '..');
const tmp = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), 'reproit-copies-')));
fs.symlinkSync(path.join(root, 'node_modules'), path.join(tmp, 'node_modules'));
fs.writeFileSync(path.join(tmp, 'package.json'), '{"type":"module"}');
const files = ['index.ts', 'edge/index.ts', 'serverless/http.ts'] as const;
type Copy = [typeof import('../src/index.ts'), typeof import('../src/edge/index.ts'), typeof import('../src/serverless/http.ts')];
const load = async (name: string): Promise<Copy> => {
  const dir = path.join(tmp, name);
  fs.cpSync(path.join(root, 'src'), dir, { recursive: true });
  return await Promise.all(files.map((f) => import(path.join(dir, f)))) as unknown as Copy;
};
const [one, edgeOne, httpOne] = await load('one');
const [two, edgeTwo, httpTwo] = await load('two');
after(() => { fake.close(); fs.rmSync(tmp, { recursive: true, force: true }); });

test('a driver that one copy tags carries the op of a request in another copy', async () => {
  assert.notEqual(one.withReproit, two.withReproit);
  const sent: string[] = [];
  class Client { async query(sql: string) { sent.push(sql); await sleep(5); } }
  one.instrumentPg({ Client });
  two.instrumentPg({ Client });
  const db = new Client();
  const handle = two.withReproit(async (req: Request) => {
    const id = new URL(req.url).searchParams.get('id');
    await sleep(Math.random() * 10);
    await db.query(`first ${id}`);
    await db.query(`second ${id}`);
    Date.now();
    one.recordValue('done', () => id);
    void one.recordValue('open', () => new Promise(() => {}));
    return new Response();
  });
  await Promise.all(Array.from({ length: 20 }, (_, id) => handle(new Request(`http://a.local/?id=${id}`))));
  await fake.frame('end', 20);
  const starts = new Map(fake.of('start').map((s) => [s.req.target, s.op]));
  assert.equal(starts.size, 20);
  const want = [...starts].flatMap(([target, op]) =>
    ['first', 'second'].map((q) => `/*reproit:${op}*/ ${q} ${target.split('=')[1]}`));
  assert.deepEqual(sent.toSorted(), want.toSorted());
  for (const { op, ticks } of fake.of('end')) {
    const id = [...starts].find(([, o]) => o === op)![0].split('=')[1];
    assert.equal(ticks.clock.length, 1, 'the clock is hooked once');
    assert.deepEqual(ticks.values, { done: [id], 'reproit:clock': ['app'] });
  }
  assert.equal(fake.connections, 1);
});

test('jobs, their nesting, and the errors of hooks work across copies', async () => {
  one.withReproitJob('charge', () => two.runOp('inner', {}, () => 1));
  await two.runJob('charge', {});
  const [outer, inner] = fake.of('start').slice(-2);
  assert.deepEqual([outer!.req.target, inner!.req.target, inner!.parent], ['/charge', '/inner', outer!.op]);
  assert.ok(new one.AuthReplayError() instanceof two.AuthReplayError);
});

test('the in-process recorder of one copy sees the hooks and HTTP calls of another copy', async () => {
  const cloud = await fakeCloud('reproit_live_test');
  const upstream = http.createServer((_q, r) => r.end('1'));
  const port = await listen(upstream);
  const env = { REPROIT_KEY: 'ab'.repeat(32), REPROIT_API_KEY: 'reproit_live_test', REPROIT_CLOUD_URL: cloud.url };
  httpOne.recordNodeHttp();
  httpTwo.recordNodeHttp();
  let upload: Promise<unknown> | undefined;
  await edgeTwo.withEdgeReproit(async () => {
    edgeOne.recordValue('flag', () => true);
    await new Promise((r) => http.get({ port }, (res) => res.resume().on('end', r)));
    return new Response('x', { status: 500 });
  })(new Request('http://w.local/x'), env, { waitUntil: (p) => { upload = p; } });
  await upload;
  const [blob] = [...cloud.blobs.values()];
  const plain = xchacha20poly1305(Buffer.from(env.REPROIT_KEY, 'hex'), blob!.subarray(5, 29)).decrypt(blob!.subarray(29));
  const { ticks, effects } = JSON.parse(Buffer.from(plain).toString()) as Json;
  assert.deepEqual([ticks.values, effects.length], [{ flag: [true] }, 1]);
  const host = { replaying: true, recordValue: <T>() => 'host' as T, verifyAuth: <T>() => 'host' as T, captureNow() {} };
  edgeOne.setHost(host);
  assert.equal(edgeTwo.recordValue('flag', () => 'live'), 'host');
  edgeTwo.setHost(undefined);
  cloud.close();
  upstream.close();
});
