import assert from 'node:assert/strict';
import http from 'node:http';
import type { AddressInfo } from 'node:net';
import { after, test } from 'node:test';
import { useFake, type FakeControl, type Json } from './fake.ts';

// Each sink answers with the reproit headers it got.
async function sink(host: string): Promise<[http.Server, string]> {
  const s = http.createServer((req, res) => res.end(JSON.stringify({
    op: req.headers['x-reproit-op'], trace: req.headers['x-reproit-trace'],
    parent: req.headers['x-reproit-parent'] })));
  await new Promise<void>((r) => s.listen(0, host, r));
  const port = (s.address() as AddressInfo).port;
  return [s, `http://${host.includes(':') ? `[${host}]` : host}:${port}`];
}
const [inSrv, inUrl] = await sink('127.0.0.1');
const [outSrv, outUrl] = await sink('127.0.0.1');
const [v6Srv, v6Url] = await sink('::1');
process.env['REPROIT_INTERNAL_HOSTS'] = ` 127.0.0.1:${new URL(inUrl).port} , [::1], bad:host:x`;
const fake: FakeControl = await useFake({ mode: 'record' });
const shim = await import('../src/index.ts');
after(() => { for (const s of [inSrv, outSrv, v6Srv]) s.close(); fake.close(); });

const viaNode = (url: string): Promise<Json> => new Promise((resolve) =>
  http.get(url, (r) => r.setEncoding('utf8').once('data', (d: string) => resolve(JSON.parse(d)))));
const viaFetch = async (url: string): Promise<Json> => (await fetch(url)).json() as Promise<Json>;

const handler = shim.withReproit(async (req: Request, ctx: { tag: string }) => {
  if (req.method === 'DELETE') throw new TypeError('no delete');
  const reason = req.headers.get('x-reason');
  if (reason) for (const r of [reason, 'second reason loses']) shim.captureNow(r);
  const calls = [viaFetch(inUrl), viaNode(inUrl), viaFetch(outUrl), viaNode(outUrl)];
  calls.push(viaFetch(v6Url));
  return Response.json({ body: await req.json(), tag: ctx.tag, seen: await Promise.all(calls) },
    { status: 201 });
});
const call = (method: string, headers: Record<string, string> = {}): Promise<Response> =>
  handler(new Request('http://app.local/pay?x=1', { method, headers,
    ...(method === 'POST' ? { body: '{"total":5}' } : {}) }), { tag: 'ctx' });

test('web wrapper: start and end frames, body intact, context passed, trace headers', async () => {
  const n = fake.of('start').length;
  const trace = 'T'.repeat(32);
  const res = await call('POST', { 'x-reproit-trace': trace, 'x-reproit-parent': 'up-op' });
  const body = (await res.json()) as Json;
  assert.equal(res.status, 201);
  assert.deepEqual([body.body, body.tag], [{ total: 5 }, 'ctx']);
  const start = await fake.frame('start', n + 1);
  assert.match(start.op, /^[0-9a-f]{16}$/);
  assert.deepEqual([start.trace, start.parent], [trace, 'up-op']);
  assert.deepEqual([start.req.method, start.req.target], ['POST', '/pay?x=1']);
  assert.deepEqual(start.req.body, { text: '{"total":5}' });
  const internal = { op: start.op, trace, parent: start.op };
  const external = { op: start.op };
  assert.deepEqual(body.seen, [internal, internal, external, external, internal]);
  const end = await fake.frame('end', n + 1);
  assert.deepEqual(end.outcome, { status: 201, error: null });
});

test('web wrapper: a new trace at the edge, a throw gives 500 and rethrows', async () => {
  const n = fake.of('start').length;
  await assert.rejects(call('DELETE', { 'x-reproit-trace': 'bad trace!' }), TypeError);
  const start = await fake.frame('start', n + 1);
  assert.match(start.trace, /^[0-9a-f]{32}$/);
  assert.equal(start.parent, undefined);
  const end = await fake.frame('end', n + 1);
  assert.equal(end.outcome.status, 500);
  assert.equal(end.outcome.error.kind, 'TypeError');
});

test('captureNow: a 2xx end carries the first reason, cut to 1,000 characters', async () => {
  const n = fake.of('end').length;
  shim.captureNow('outside an op does nothing');
  await call('POST', { 'x-reason': 'é'.repeat(1200) });
  const end = await fake.frame('end', n + 1);
  assert.equal(end.outcome.status, 201);
  assert.equal(end.outcome.capture_reason, 'é'.repeat(1000));
});

test('assert and unreachable: a pass is a no-op, a failure sets capture_reason', async () => {
  const n = fake.of('end').length;
  shim.assert(false, 'outside an op does nothing');
  shim.unreachable('outside an op does nothing');
  for (const check of [() => shim.assert(1, 'holds'), () => shim.assert(0, 'negative balance'),
    () => shim.unreachable('unknown state')]) {
    await shim.withReproit(async () => { check(); return new Response('ok'); })(
      new Request('http://app.local/check'));
  }
  const ends = await Promise.all([1, 2, 3].map((i) => fake.frame('end', n + i)));
  assert.deepEqual(ends.map((e) => [e.outcome.status, e.outcome.capture_reason]),
    [[200, undefined], [200, 'negative balance'], [200, 'unknown state']]);
});

test('runOp: record sends a JOB start, keeps the outer trace, and reports a throw', async () => {
  const n = fake.of('start').length;
  assert.equal(await shim.runOp('mail', { to: 'a' }, (p) => `sent ${p.to}`), 'sent a');
  const top = await fake.frame('start', n + 1);
  const body = { text: '{"to":"a"}' };
  assert.deepEqual(top.req, { method: 'JOB', target: '/mail', headers: [], body });
  assert.match(top.trace, /^[0-9a-f]{32}$/);
  assert.equal(top.parent, undefined);
  assert.deepEqual((await fake.frame('end', n + 1)).outcome, { status: 200, error: null });
  const nested = shim.withReproit(async () => {
    const boom = (): never => { throw new RangeError('x'); };
    await assert.rejects(shim.runOp('fail', null, boom), RangeError);
    return new Response('ok');
  });
  await nested(new Request('http://app.local/n', { headers: { 'x-reproit-trace': 'tr-1' } }));
  const [outer, inner] = [await fake.frame('start', n + 2), await fake.frame('start', n + 3)];
  assert.deepEqual([inner.trace, inner.parent], ['tr-1', outer.op]);
  const ends = [await fake.frame('end', n + 2), await fake.frame('end', n + 3)];
  const failed = ends.find((e) => e.op === inner.op)!;
  assert.equal(failed.outcome.error.kind, 'RangeError');
  assert.equal(await shim.runOp('big', 10n, (p) => p + 1n), 11n);
  assert.equal(fake.of('start').length, n + 3);
});

test('web wrapper: a streamed body over the cap still reaches the handler whole',
  { timeout: 10_000 }, async () => {
    const chunk = new Uint8Array(64 * 1024).fill(97);
    let left = 80; // 5 MiB, over the 4 MiB cap.
    const body = new ReadableStream<Uint8Array>({
      pull: (c) => { if (left-- > 0) c.enqueue(chunk); else c.close(); },
    });
    let sql = '';
    const echo = shim.withReproit(async (req: Request) => {
      sql = shim.tagSql('SELECT 1');
      return new Response(String((await req.arrayBuffer()).byteLength));
    });
    const req = new Request('http://app.local/up', { method: 'POST', body, duplex: 'half' });
    assert.equal(await (await echo(req)).text(), String(80 * chunk.length));
    // Its calls carry its own op. Without a tag the engine gave them to another request in flight.
    const skip = fake.of('skip').at(-1)!;
    assert.deepEqual([skip.target, skip.reason, sql],
      ['/up', 'too_large', `/*reproit:${skip.op}*/ SELECT 1`]);
    // Under the cap, but the JSON line of a body of NUL bytes is over the 8 MiB of the engine.
    const nul = new Request('http://app.local/nul', { method: 'POST', body: '\0'.repeat(2 << 20) });
    assert.equal(await (await echo(nul)).text(), String(2 << 20));
    assert.deepEqual([fake.of('skip').at(-1)!.target, sql],
      ['/nul', `/*reproit:${fake.of('skip').at(-1)!.op}*/ SELECT 1`]);
  });
