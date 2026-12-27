import assert from 'node:assert/strict';
import { once } from 'node:events';
import http from 'node:http';
import net from 'node:net';
import { after, test } from 'node:test';
import pg from 'pg';
import { xchacha20poly1305 } from '@noble/ciphers/chacha.js';
import { type Json, fakeCloud, listen } from './fake.ts';

const KEY = 'ab'.repeat(32);
const cloud = await fakeCloud('reproit_live_test');
Object.assign(process.env, { REPROIT_KEY: KEY, REPROIT_API_KEY: 'reproit_live_test', REPROIT_CLOUD_URL: cloud.url });
const { captureNow, instrumentPg, withLambda, withVercel } = await import('../src/serverless/index.ts');
after(() => cloud.close());

const captures = (): Json[] => {
  const all = [...cloud.blobs.values()].map((blob) => {
    const plain = xchacha20poly1305(Buffer.from(KEY, 'hex'), blob.subarray(5, 29)).decrypt(blob.subarray(29));
    return JSON.parse(Buffer.from(plain).toString()) as Json;
  });
  cloud.blobs.clear();
  return all;
};
const context = { awsRequestId: 'r-1', functionName: 'shop', getRemainingTimeInMillis: () => 30_000 };
const boom = async (): Promise<never> => { throw new Error('boom'); };

test('an event with very many secrets is redacted in time, and the limit covers the redaction', async () => {
  const items: Json[] = Array.from({ length: 20_000 }, (_, n) => ({ token: `token-value-${String(n).padStart(6, '0')}` }));
  items.push({ note: 'see token-value-000007' });
  await assert.rejects(withLambda(boom, { cooldownSecs: 0, timeoutSecs: 10 })({ items }, context), /boom/);
  const [cap] = captures();
  const text = cap!['job'].payload.text as string;
  assert.ok(!text.includes('token-value-'));
  const out = JSON.parse(text).items;
  assert.equal(out.at(-1).note, `see ${out[7].token}`);
  const start = performance.now();
  await assert.rejects(withLambda(boom, { cooldownSecs: 0, timeoutSecs: 0.02 })({ items }, context), /boom/);
  assert.ok(performance.now() - start < 500, 'the function waited longer than its limit');
  assert.equal(captures().length, 0);
});

test('a limit that is no whole number of milliseconds, or too large, keeps the result', async () => {
  for (const timeoutSecs of [1.0005, Infinity]) {
    await assert.rejects(withLambda(boom, { cooldownSecs: 0, timeoutSecs })({}, context), /boom/);
    assert.equal(captures().length, 1);
  }
});

test('the cookies of an event that is a job are masked', async () => {
  const event = { requestContext: { eventType: 'CONNECT' }, headers: { Cookie: 'sid=cookie-secret-1; b=cookie-secret-2' },
    multiValueHeaders: { cookie: ['sid=cookie-secret-1'], 'Set-Cookie': ['t=cookie-secret-3; Path=/'] },
    cookies: { sid: 'cookie-secret-1' }, inner: JSON.stringify({ cookie: 'bare-cookie-secret-4' }), cookieConsent: true };
  await assert.rejects(withLambda(boom, { cooldownSecs: 0 })(event, context), /boom/);
  const [cap] = captures();
  assert.ok(!JSON.stringify(cap).includes('cookie-secret'));
  const out = JSON.parse(cap!['job'].payload.text);
  assert.ok(out.headers.Cookie.startsWith(`sid=${out.cookies.sid}; b=tok_`));
  assert.match(out.multiValueHeaders['Set-Cookie'][0], /^t=tok_[0-9a-f]{16}; Path=\/$/);
  assert.equal(out.cookieConsent, true);
});

test('the patches of the app stay, and the app and the capture both see their values', async () => {
  const real = { now: Date.now, random: Math.random, fetch: globalThis.fetch };
  const calls: string[] = [];
  try {
    Math.random = () => 0.25;
    const before = Math.random;
    const handler = withLambda(async () => {
      if (Date.now === undefined) return;
      const inner = globalThis.fetch;
      globalThis.fetch = async (...args) => { calls.push('fetch'); return inner(...args); };
      assert.equal(Math.random(), 0.25);
      Date.now();
      await fetch(`${cloud.url}/anything`).then((r) => r.text());
      throw new Error('boom');
    }, { cooldownSecs: 0 });
    await assert.rejects(handler({}, context), /boom/);
    const patched = globalThis.fetch;
    assert.notEqual(patched, real.fetch, 'the wrapper removed the patch that the handler made');
    await assert.rejects(handler({}, context), /boom/);
    const both = captures();
    assert.deepEqual(both.map((c) => [c['ticks'].rand, c['ticks'].clock.length, c['effects'].length]), [[[0.25], 1, 1], [[0.25], 1, 1]]);
    assert.equal(calls.length, 3, 'the second call went through both patches');
    assert.equal(Math.random, before);
    assert.equal(Date.now, real.now);
  } finally {
    Object.assign(globalThis, { fetch: real.fetch });
    Object.assign(Math, { random: real.random });
  }
});

test('a Vercel response is over after the first end, although its bytes wait for the upload', async () => {
  const seen: unknown[] = [];
  const handler = withVercel((_q: http.IncomingMessage, s: http.ServerResponse) => {
    s.statusCode = 500;
    s.end('error-page');
    seen.push(s.writableEnded, s.headersSent);
    s.statusCode = 200;
    if (!s.writableEnded) s.end('fallback');
  }, { cooldownSecs: 0 });
  const server = http.createServer((q, s) => void handler(q, s));
  const url = `http://127.0.0.1:${await listen(server)}`;
  try {
    for (const method of ['GET', 'HEAD', 'GET']) {
      const res = await fetch(url, { method });
      assert.equal(cloud.blobs.size, 1, 'the response came before the upload');
      assert.deepEqual([res.status, await res.text()], [500, method === 'HEAD' ? '' : 'error-page']);
      captures();
    }
    assert.deepEqual(seen, [true, true, true, true, true, true]);
  } finally {
    server.close();
    server.closeAllConnections();
  }
});

test('a Vercel request whose client left is no 200, and it leaves no op behind', async () => {
  const real = Date.now;
  const handler = withVercel(async (req: http.IncomingMessage, _res: http.ServerResponse) => {
    if (req.url === '/marked') captureNow('stale price');
    await new Promise(() => {});
  }, { cooldownSecs: 0 });
  for (const wait of [0, 50]) {
    // Without a wait the handler starts only after the connection is closed.
    const server = http.createServer((req, res) => {
      if (wait) return void handler(req, res);
      res.once('close', () => void handler(req, res));
    });
    const port = await listen(server);
    server.unref();
    for (const path of ['/hang', '/marked']) {
      const req = http.get({ port, path, agent: false }).on('error', () => {});
      await once(server, 'request');
      await new Promise((r) => setTimeout(r, wait));
      req.destroy();
      await new Promise((r) => setTimeout(r, 200));
      assert.equal(Date.now, real, `${path} is still open`);
    }
  }
  const outcomes = captures().map((c) => c['outcome']);
  assert.deepEqual(outcomes, [{ status: 499, error: null, capture_reason: 'stale price' }]);
});

/** A Postgres that accepts every login and answers each Sync with one empty result. */
const postgres = net.createServer((socket) => {
  const msg = (tag: string, body: Buffer): Buffer => {
    const head = Buffer.alloc(5);
    head.write(tag);
    head.writeInt32BE(body.length + 4, 1);
    return Buffer.concat([head, body]);
  };
  const ready = msg('Z', Buffer.from('I'));
  let started = false;
  let answers: Buffer[] = [];
  socket.on('error', () => {});
  socket.on('data', (data: Buffer) => {
    if (!started) { started = true; socket.write(Buffer.concat([msg('R', Buffer.alloc(4)), ready])); return; }
    for (let at = 0; at < data.length; at += 1 + data.readInt32BE(at + 1)) {
      const kind = String.fromCharCode(data[at]!);
      if (kind === 'P') answers.push(msg('1', Buffer.alloc(0)));
      if (kind === 'B') answers.push(msg('2', Buffer.alloc(0)));
      if (kind === 'D') answers.push(msg('n', Buffer.alloc(0)));
      if (kind === 'E') answers.push(msg('C', Buffer.from('SELECT 0\0')));
      if (kind === 'S') { const out = Buffer.concat([...answers, ready]); answers = []; setTimeout(() => socket.write(out), 5); }
    }
  });
});

test('a named statement belongs to the request that sent it, and other requests stay captured', async () => {
  instrumentPg(pg);
  const pool = new pg.Pool({ host: '127.0.0.1', port: await listen(postgres), user: 'u', database: 'd', max: 1 });
  try {
    const handler = withLambda(async (event: { n: number }) => {
      const query = { name: 'by-id', text: 'SELECT $1', values: [String(event.n)] };
      if (event.n % 2) await pool.query(query);
      else if (event.n % 4) await pool.query({ name: 'by-id', text: 'SELECT $1' }, [String(event.n)]);
      else await new Promise((r) => setTimeout(r, 30));
      assert.deepEqual(query.values, [String(event.n)]);
      throw new Error('boom');
    }, { cooldownSecs: 0 });
    for (let round = 0; round < 2; round++) {
      await Promise.allSettled(Array.from({ length: 12 }, (_, n) => handler({ n }, context)));
      const all = captures();
      assert.equal(all.length, 12);
      for (const cap of all) {
        const { n } = JSON.parse(cap['job'].payload.text);
        const params = cap['effects'].flatMap((e: Json) => e['call'].postgres.steps.flatMap((s: Json) => s['params']));
        assert.deepEqual(params, n % 4 ? [{ text: String(n) }] : [], `request ${n}`);
      }
    }
  } finally {
    await pool.end();
    postgres.close();
  }
});
