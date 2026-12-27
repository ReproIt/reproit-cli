import assert from 'node:assert/strict';
import http from 'node:http';
import { createRequire } from 'node:module';
import { after, test } from 'node:test';
import { xchacha20poly1305 } from '@noble/ciphers/chacha.js';
import { type Json, fakeCloud, listen } from './fake.ts';

const KEY = 'ab'.repeat(32);
const SECRETS = { header: 'sk_live_slsHeaderSecret01', cookie: 'sls-cookie-secret-02', body: 'pw-3', query: 'sls-query-secret-04',
  claim: 'sls-claim-secret-05', queue: 'q6', reply: 'sls-reply-secret-07' };
const cloud = await fakeCloud('reproit_live_test');
const upstream = http.createServer((_q, r) => r.end(JSON.stringify({ token: SECRETS.reply, rate: 1.5 })));
const upstreamUrl = `http://127.0.0.1:${await listen(upstream)}`;
// Accepts a call and never answers it.
const stuck = http.createServer(() => {});
const stuckUrl = `http://127.0.0.1:${await listen(stuck)}`;
Object.assign(process.env, { REPROIT_KEY: KEY, REPROIT_API_KEY: 'reproit_live_test', REPROIT_CLOUD_URL: cloud.url });
const { captureNow, withLambda, withVercel } = await import('../src/serverless/index.ts');
const { PgTap } = await import('../src/serverless/pg-wire.ts');
const { encodeReply } = await import('../src/serverless/redis.ts');
const { requestOf, restoredEvent, savedEvent } = await import('../src/serverless/event.ts');
const { enter, initStorage, leave, newOp } = await import('../src/edge/ops.ts');
const { bodyBytes } = await import('../src/edge/capsule.ts');
const { serialize } = createRequire(createRequire(import.meta.url).resolve('pg'))('pg-protocol') as Json;
after(() => { for (const s of [upstream, stuck]) { s.close(); s.closeAllConnections(); } cloud.close(); });

const opened = (): Json => {
  assert.equal(cloud.blobs.size, 1);
  const blob = [...cloud.blobs.values()][0]!;
  const plain = xchacha20poly1305(Buffer.from(KEY, 'hex'), blob.subarray(5, 29)).decrypt(blob.subarray(29));
  cloud.blobs.clear();
  return JSON.parse(Buffer.from(plain).toString()) as Json;
};
const context = { awsRequestId: 'r-1', functionName: 'shop', getRemainingTimeInMillis: () => 30_000 };
const v2 = (body: Json): Json => ({
  version: '2.0', rawPath: '/orders', rawQueryString: `a=1&token=${SECRETS.query}`, cookies: [`sid=${SECRETS.cookie}`],
  headers: { authorization: `Bearer ${SECRETS.header}`, 'x-reproit-trace': 'trace-1' }, isBase64Encoded: false,
  queryStringParameters: { a: '1', token: SECRETS.query },
  requestContext: { http: { method: 'POST' }, authorizer: { lambda: { sessionToken: SECRETS.claim, user: 'u1' } } },
  body: JSON.stringify(body),
});
const v1 = (): Json => ({
  httpMethod: 'POST', path: '/v1/orders', headers: { 'Content-Type': 'text/plain', Cookie: 'b=2' }, isBase64Encoded: true,
  multiValueHeaders: { 'Content-Type': ['text/plain'], Cookie: ['b=2'] }, queryStringParameters: { a: '2', 'b c': '&' },
  multiValueQueryStringParameters: { a: ['1', '2'], 'b c': ['&'] }, requestContext: { stage: 'prod' },
  body: Buffer.from([0xff, 0, 1]).toString('base64'), pathParameters: { id: '7' },
});

test('an API Gateway failure is redacted everywhere, and the error reaches Lambda unchanged', async () => {
  const boom = new TypeError(`no price for ${SECRETS.cookie}`);
  const handler = withLambda(async () => {
    await (await fetch(`${upstreamUrl}/rates`, { headers: { authorization: `Bearer ${SECRETS.header}` } })).json();
    throw boom;
  }, { service: 'shop', cooldownSecs: 0 });
  await assert.rejects(handler(v2({ password: SECRETS.body, note: SECRETS.query }), context), (e) => e === boom);
  const cap = opened();
  for (const [name, secret] of Object.entries(SECRETS)) {
    assert.ok(!JSON.stringify([cap, cloud.metas]).includes(secret), `leaked the ${name} secret`);
  }
  assert.deepEqual([cap['request'].method, cap['trace_id'], cap['service'], cap['outcome'].error.kind], ['POST', 'trace-1', 'shop', 'TypeError']);
  assert.equal(cap['ticks'].values['lambda:event'][0].requestContext.authorizer.lambda.user, 'u1');
  assert.equal(cap['ticks'].values['lambda:context'][0].awsRequestId, 'r-1');
  assert.match(cloud.metas.at(-1)!['route'], /^POST \/orders$/);
});

test('a queue event is a job, and a secret inside a message body is redacted', async () => {
  const event = { Records: [{ messageId: 'm-1', body: JSON.stringify({ id: 7, deep: [{ password: SECRETS.queue }] }) },
    { messageId: 'm-2', body: '{ "id":  8 }' }] };
  const result = { batchItemFailures: [{ itemIdentifier: 'm-1' }] };
  assert.equal(await withLambda(async () => result, { jobName: 'orders', cooldownSecs: 0 })(event, context), result);
  const cap = opened();
  assert.deepEqual([cap['request'].method, cap['request'].target, cap['job'].name], ['JOB', '/orders', 'orders']);
  assert.equal(cap['outcome'].capture_reason, 'the batch response reports failed items');
  const [first, second] = JSON.parse(cap['job'].payload.text).Records;
  assert.match(first.body, /^\{"id":7,"deep":\[\{"password":"tok_[0-9a-f]{16}"\}\]\}$/);
  assert.equal(second.body, '{ "id":  8 }', 'a message with no secret keeps its bytes');
  assert.equal(cloud.metas.at(-1)!['route'], 'job:orders');
});

test('a passing invocation, an ignored path, and a missing key store nothing', async () => {
  const fail = async () => ({ statusCode: 500 });
  await withLambda(async () => ({ statusCode: 404 }))(v2({}), context);
  await withLambda(fail, { ignorePaths: ['/orders'] })(v2({}), context);
  delete process.env['REPROIT_KEY'];
  const off = withLambda(fail);
  process.env['REPROIT_KEY'] = KEY;
  assert.deepEqual(await off(v2({}), context), { statusCode: 500 });
  assert.equal(cloud.blobs.size, 0);
});

test('a down or a stuck Cloud never changes the result, and the wait has a limit', async (t) => {
  const timed = async (opts: Json, left = 30_000): Promise<number> => {
    const start = performance.now();
    const handler = withLambda(async () => ({ statusCode: 503 }), { cooldownSecs: 0, ...opts });
    assert.deepEqual(await handler(v2({}), { ...context, getRemainingTimeInMillis: () => left }), { statusCode: 503 });
    return performance.now() - start;
  };
  assert.ok(await timed({ cloudUrl: 'http://127.0.0.1:1' }) < 1_000);
  const waited = await timed({ cloudUrl: stuckUrl, timeoutSecs: 0.3 });
  assert.ok(waited >= 250 && waited < 1_500, `waited ${waited} ms`);
  // A cold start on 128 MB needs more than 2 s for its upload.
  const limit = t.mock.method(AbortSignal, 'timeout');
  await timed({});
  opened();
  assert.deepEqual(limit.mock.calls.map((c) => c.arguments[0]), [5_000]);
  // An invocation with 700 ms left keeps 500 ms of it.
  assert.ok(await timed({ cloudUrl: stuckUrl }, 700) < 1_000);
  assert.ok(await timed({ cloudUrl: stuckUrl }, 400) < 200, 'no time left means no upload');
});

test('events keep their shape through a save and a restore', () => {
  for (const event of [v2({ id: 1 }), v1()]) {
    const saved = savedEvent(event);
    assert.ok(!JSON.stringify(saved).includes('text/plain') && !JSON.stringify(saved).includes(SECRETS.header));
    assert.deepEqual(restoredEvent(saved, requestOf(event)), event);
  }
  assert.equal(requestOf(v1()).target, '/v1/orders?a=1&a=2&b+c=%26');
});

test('Vercel hands the upload to waitUntil, and without it the response waits', async () => {
  const symbol = Symbol.for('@vercel/request-context');
  const handler = withVercel(async (_r: Request) => { captureNow('wrong total'); return new Response('ok'); }, { cooldownSecs: 0 });
  assert.equal(await (await handler(new Request('http://a.local/x'))).text(), 'ok');
  assert.equal(opened()['outcome'].capture_reason, 'wrong total');
  const work: Promise<unknown>[] = [];
  Object.assign(globalThis, { [symbol]: { get: () => ({ waitUntil: (p: Promise<unknown>) => work.push(p) }) } });
  try {
    await handler(new Request('http://a.local/x'));
    assert.deepEqual([cloud.blobs.size, work.length], [0, 1], 'the response did not wait');
    await Promise.all(work);
    opened();
  } finally {
    delete (globalThis as Record<symbol, unknown>)[symbol];
  }
});

test('a Vercel Node handler that throws or that meets a stuck Cloud still answers', async () => {
  const serve = async (handler: (q: http.IncomingMessage, s: http.ServerResponse) => unknown): Promise<string> => {
    const server = http.createServer((q, s) => void Promise.resolve(handler(q, s)).catch((e: Error) => s.writeHead(500).end(`platform: ${e.message}`)));
    const res = await fetch(`http://127.0.0.1:${await listen(server)}/api`, { method: 'POST', body: 'raw body' });
    server.close();
    return `${res.status} ${await res.text()}`;
  };
  assert.equal(await serve(withVercel(async (_q, _s) => { throw new Error('boom'); }, { cooldownSecs: 0 })), '500 platform: boom');
  assert.deepEqual(opened()['request'].body, { text: 'raw body' });
  const slow = withVercel((_q, s) => s.writeHead(500).end('mine'), { cloudUrl: stuckUrl, timeoutSecs: 0.2, cooldownSecs: 0 });
  assert.equal(await serve(slow), '500 mine');
});

const frame = (tag: string, body = ''): Buffer => {
  const head = Buffer.alloc(5);
  head.write(tag);
  head.writeInt32BE(body.length + 4, 1);
  return Buffer.concat([head, Buffer.from(body, 'latin1')]);
};
const op = (id: string) => newOp(id, 't', undefined, []);
const wires = (o: ReturnType<typeof op>): string[] => o.effects.map((e) => {
  const reply = e!.reply as { postgres: { wire: Parameters<typeof bodyBytes>[0] } };
  return Buffer.from(bodyBytes(reply.postgres.wire)).toString('latin1').replace(/[\0-\x1f]/g, '');
});

test('the Postgres tap gives overlapping requests their own calls and removes its comment', async () => {
  await initStorage();
  const [a, b, tap] = [op('aaaa'), op('bbbb'), new PgTap()];
  enter(a, () => enter(b, () => {
    // Only the tag that the SDK put in front goes. The same text in a literal is data of the app.
    assert.deepEqual(tap.sent(serialize.query("/*reproit:aaaa*/ SELECT '/*reproit:b*/ '")), serialize.query("SELECT '/*reproit:b*/ '"));
    tap.sent(serialize.query('/*reproit:bbbb*/ SELECT 2'));
    // Replies come in pieces that do not follow the messages.
    const bytes = Buffer.concat([frame('C', 'SELECT 1\0'), frame('Z', 'I'), frame('C', 'SELECT 2\0'), frame('Z', 'I')]);
    for (const byte of bytes) tap.received(Buffer.from([byte]));
  }));
  leave(a); leave(b);
  assert.deepEqual(new PgTap().sent(serialize.query("SELECT '/*reproit:b*/ '")), serialize.query("SELECT '/*reproit:b*/ '"));
  assert.deepEqual([wires(a), wires(b)], [['CSELECT 1ZI'], ['CSELECT 2ZI']]);
  assert.deepEqual([a.ambiguous, b.ambiguous, a.lost, b.lost], [false, false, false, false]);
});

test('a warm named statement is recorded as a fresh process sends it', async () => {
  await initStorage();
  const tap = new PgTap();
  const run = (o: ReturnType<typeof op>, parse: boolean): void => enter(o, () => {
    if (parse) tap.sent(serialize.parse({ name: 'q', text: 'SELECT $1', types: [] }));
    tap.sent(Buffer.concat([serialize.bind({ statement: 'q', values: ['7'] }), serialize.execute(), serialize.sync()]));
    tap.received(Buffer.concat([...(parse ? [frame('1')] : []), frame('2'), frame('C', 'SELECT 1\0'), frame('Z', 'I')]));
    leave(o);
  });
  const [cold, warm] = [op('cold'), op('warm')];
  run(cold, true);
  run(warm, false);
  assert.equal(warm.effects[0]!.key, cold.effects[0]!.key);
  assert.deepEqual(wires(warm), wires(cold));
});

test('session setup of a warm connection is support, and a script that only starts with SET is not', async () => {
  await initStorage();
  const [tap, later] = [new PgTap(), op('later')];
  const reply = Buffer.concat([frame('C', 'SET\0'), frame('Z', 'I')]);
  tap.sent(serialize.query("SET timezone = 'UTC'"));
  tap.received(reply);
  enter(later, () => {
    tap.sent(serialize.query("SET a = 'b'; DELETE FROM orders"));
    tap.received(reply);
  });
  leave(later);
  assert.equal(later.effects.length, 1);
  assert.equal(later.support.length, 1);
});

test('a handler that returns nothing runs once', async () => {
  let runs = 0;
  await withLambda(() => { runs++; })({}, context);
  await initStorage();
  const o = op('once');
  enter(o, () => { runs++; });
  leave(o);
  assert.equal(runs, 2);
});

test('COPY drops the capture of its op, and an idle connection that closes drops none', async () => {
  await initStorage();
  const [idle, tap, o] = [new PgTap(), new PgTap(), op('copy')];
  enter(o, () => {
    idle.stop();
    assert.equal(o.lost, false);
    tap.sent(serialize.query('COPY orders TO STDOUT'));
    tap.received(frame('H', '\0\0\0'));
  });
  leave(o);
  assert.equal(o.lost, true);
});

test('Redis replies are encoded as RESP2, and as RESP3 for the types that only RESP3 has', () => {
  const text = (v: unknown): string => encodeReply(v).toString().replaceAll('\r\n', '|');
  assert.equal(text(['a', 1, null, Buffer.from('é'), []]), '*5|$1|a|:1|$-1|$2|é|*0|');
  assert.equal(text({ a: 1.5 }), '%1|$1|a|,1.5|');
  assert.equal(text(new Error('ERR bad\r\nline')), '-ERR bad  line|');
  assert.throws(() => encodeReply('\ufffd'), /UTF-8/);
});
