// The production wrapper of the edge: `env`, the inbound body, and `fetch` must work as without it.
import assert from 'node:assert/strict';
import http from 'node:http';
import { after, test } from 'node:test';
import { setFlagsFromString } from 'node:v8';
import { runInNewContext } from 'node:vm';
import { xchacha20poly1305 } from '@noble/ciphers/chacha.js';
import { type EdgeOptions, captureNow, withEdgeReproit } from '../src/edge/index.ts';
import { fakeCloud, listen, type Json } from './fake.ts';

const cloud = await fakeCloud('reproit_live_test');
const keys = { REPROIT_KEY: 'ab'.repeat(32), REPROIT_API_KEY: 'reproit_live_test', REPROIT_CLOUD_URL: cloud.url };
const echo = http.createServer((q, s) => {
  const chunks: Buffer[] = [];
  q.on('data', (c: Buffer) => chunks.push(c)).on('end', () => s.end(JSON.stringify({ method: q.method, headers: q.headers,
    body: Buffer.concat(chunks).toString() })));
});
const echoUrl = `http://127.0.0.1:${await listen(echo)}/`;
after(() => { cloud.close(); echo.close(); echo.closeAllConnections(); });

type Handler = (req: Request, env: any) => Response | Promise<Response>;
/** Runs one request and returns its response, or what it threw, and the capture. */
async function run(handler: Handler, req = new Request('http://w.local/x'), env: object = keys, opts: EdgeOptions = {}) {
  const waits: Promise<unknown>[] = [];
  const wrapped = withEdgeReproit(handler, { cooldownSecs: 0, ...opts });
  const out = await Promise.resolve(wrapped(req, env as Record<string, unknown>, { waitUntil: (p) => void waits.push(p) }))
    .then((res) => ({ res, err: undefined }), (err: unknown) => ({ res: undefined, err }));
  await Promise.all(waits);
  const [blob] = [...cloud.blobs.values()];
  cloud.blobs.clear();
  const plain = blob && xchacha20poly1305(Buffer.from(keys.REPROIT_KEY, 'hex'), blob.subarray(5, 29)).decrypt(blob.subarray(29));
  return { ...out, cap: plain && JSON.parse(Buffer.from(plain).toString()) as Json };
}
const failed = (): Response => new Response('x', { status: 500 });

const makeD1 = () => ({ prepare: (sql: string) => ({ all: async () => ({ results: [sql] }) }), batch: async () => [], exec: async () => ({}) });

test('env: a spread, the keys, and JSON hold every binding, and D1 is recorded from each of them', async () => {
  for (const fix of [(e: object) => e, Object.freeze, Object.seal]) {
    const DB = makeD1();
    const env = fix({ ...keys, API_KEY: 'k', DB, KV: { get: () => 1 }, [Symbol.for('s')]: 2 }) as Json;
    const before = Object.getOwnPropertyDescriptors(env);
    let seen: Json = {};
    const { err, cap } = await run(async (_req, e: Json) => {
      const { API_KEY, ...rest } = e;
      seen = { spread: { ...e }, keys: Object.keys(e), json: JSON.stringify(e), API_KEY, rest };
      assert.equal(e['DB'], e['DB']);
      assert.equal(e['DB'], seen['spread'].DB);
      assert.notEqual(e['DB'], DB);
      await e['DB'].prepare('SELECT 1').all();
      await seen['spread'].DB.prepare('DELETE 2').all();
      return failed();
    }, undefined, env);
    assert.equal(err, undefined);
    assert.deepEqual({ ...seen['spread'], DB }, { ...env });
    assert.deepEqual([seen['keys'], seen['json'], seen['API_KEY']], [Object.keys(env), JSON.stringify(env), 'k']);
    assert.equal(Object.keys(seen['rest']).length, Object.keys(env).length - 1);
    assert.deepEqual(Object.keys(cap!['ticks'].values).map((n) => n.split(':')[3]).sort(), ['delete', 'select']);
    assert.deepEqual(Object.getOwnPropertyDescriptors(env), before, 'the env of the caller changed');
  }
});

test('env: hidden, inherited, and native bindings work, with their own `this`', async () => {
  type Bag = Record<'MINE' | 'HIDDEN' | 'OWN' | keyof typeof keys, unknown>;
  class Native {
    #secret = 's';
    #db = makeD1();
    calls = 0;
    get SECRET() { return this.#secret; }
    get DB() { return this.#db; }
    read() { return this.#secret; }
  }
  const env = Object.assign(new Native(), keys) as unknown as Native & Bag;
  Object.defineProperty(env, 'HIDDEN', { value: 'h' });
  Object.defineProperty(env, 'OWN', { enumerable: true, get(this: Native) { this.calls++; return this.read(); } });
  const { err, cap } = await run(async (_req, e: Native & Bag) => {
    assert.deepEqual([e.SECRET, e.read(), e['HIDDEN'], e['OWN'], { ...e }['OWN']], ['s', 's', 'h', 's', 's']);
    assert.deepEqual([(e as object) instanceof Native, e['constructor'] as unknown === Native, 'SECRET' in e], [true, true, true]);
    assert.deepEqual(Object.keys(e), Object.keys(env));
    await e.DB.prepare('SELECT 1').all();
    e['MINE'] = 1;
    assert.equal(e['MINE'], 1);
    delete (e as Partial<Bag>)['REPROIT_KEY'];
    assert.equal(e['REPROIT_KEY'], undefined);
    return failed();
  }, undefined, env);
  assert.equal(err, undefined);
  assert.equal(Object.keys(cap!['ticks'].values).length, 1);
  assert.deepEqual([env['MINE'], env['REPROIT_KEY']], [undefined, keys.REPROIT_KEY]);
});

test('env: without D1 it is the very object of the caller, and an RPC binding is no D1', async () => {
  // A service binding has a remote method for every name.
  const service = new Proxy({}, { get: () => () => 'rpc' }) as Json;
  const env = { ...keys, SVC: service };
  let got: unknown;
  await run((_req, e) => { got = e; return new Response(e.SVC.add(1)); }, undefined, env);
  assert.ok(got === env);
  await run((_req, e) => { got = e.SVC; return new Response('ok'); }, undefined, { ...env, DB: makeD1() }, { d1: ['DB', 'SVC'] });
  assert.ok(got === service);
});

const MIB = 1 << 20;
/** An upload that counts what it gave and what was cancelled. */
function upload(chunks: number, size: number, headers: Record<string, string> = {}) {
  const src = { pulled: 0, cancelled: undefined as unknown };
  const body = new ReadableStream<Uint8Array>({
    pull(c) { if (src.pulled < chunks) c.enqueue(new Uint8Array(size).fill(src.pulled++ % 251)); else c.close(); },
    cancel(why) { src.cancelled = why; },
  }, { highWaterMark: 0 });
  const req = new Request('http://w.local/up', { method: 'POST', body, headers, duplex: 'half' });
  return { src, req };
}
setFlagsFromString('--expose-gc');
global.gc ??= runInNewContext('gc') as NodeJS.GCFunction;
const buffers = (): number => { global.gc!(); global.gc!(); return process.memoryUsage().arrayBuffers; };

test('body: a large upload without a true length holds a bounded buffer', { timeout: 60_000 }, async () => {
  for (const headers of [{}, { 'content-length': '10' }]) {
    for (const reads of ['all', 'slowly', 'never']) {
      const { src, req } = upload(128, MIB, headers as Record<string, string>);
      const before = buffers();
      let held = 0;
      let bytes = 0;
      const { err, cap } = await run(async (r) => {
        if (reads !== 'never') {
          const reader = r.body!.getReader();
          for (let c = await reader.read(); !c.done; c = await reader.read()) {
            bytes += c.value.length;
            if (reads === 'slowly') await new Promise((ok) => setImmediate(ok));
            if (src.pulled % 32 === 0) held = Math.max(held, buffers() - before);
          }
        }
        return failed();
      }, req);
      assert.equal(err, undefined);
      held = Math.max(held, buffers() - before);
      assert.ok(held < 12 * MIB, `${reads} ${JSON.stringify(headers)}: ${Math.round(held / MIB)} MiB held`);
      assert.equal(bytes, reads === 'never' ? 0 : 128 * MIB);
      assert.ok(src.pulled <= (reads === 'never' ? 6 : 128), `${src.pulled} chunks pulled`);
      assert.equal(cap, undefined, 'a body over the limit makes no capture');
    }
  }
});

const text = 'h\u00e9llo '.repeat(1000);
const send = (headers: Record<string, string> = {}): Request => new Request('http://w.local/up?a=1', { method: 'POST',
  headers, duplex: 'half', body: new Blob([text]).stream() });

test('body: each way to read a small body gives it whole, and the capture has it', async () => {
  const join = async (s: AsyncIterable<Uint8Array>): Promise<string> => {
    const all: Uint8Array[] = [];
    for await (const c of s) all.push(c);
    return Buffer.concat(all).toString();
  };
  const ways: Record<string, (r: Request) => Promise<string>> = {
    text: (r) => r.text(),
    bytes: async (r) => Buffer.from(await r.arrayBuffer()).toString(),
    blob: async (r) => (await r.blob()).text(),
    iterate: (r) => join(r.body!),
    values: (r) => join(r.body!.values()),
    tee: async (r) => { const [a, b] = r.body!.tee(); return (await Promise.all([join(a), join(b)]))[1]!; },
    clone: async (r) => { const c = r.clone(); const first = await c.text(); assert.equal(await r.text(), first); return first; },
    pipeThrough: (r) => new Response(r.body!.pipeThrough(new TransformStream())).text(),
    pipeTo: async (r) => {
      const t = new TransformStream<Uint8Array, Uint8Array>();
      const [out] = await Promise.all([new Response(t.readable).text(), r.body!.pipeTo(t.writable)]);
      assert.equal(r.body!.locked, false);
      return out;
    },
    'new Request': (r) => new Request(r).text(),
    'as init': (r) => new Request('http://other.local/', r).text(),
    byob: async (r) => {
      const reader = r.body!.getReader({ mode: 'byob' });
      let out = Buffer.alloc(0);
      for (let c = await reader.read(new Uint8Array(100)); !c.done; c = await reader.read(new Uint8Array(100))) {
        out = Buffer.concat([out, c.value]);
      }
      return out.toString();
    },
  };
  for (const [name, read] of Object.entries(ways)) {
    let got = '';
    const { err, cap } = await run(async (r) => { got = await read(r); return failed(); }, send());
    assert.equal(err, undefined, `${name}: ${err}`);
    assert.equal(got, text, name);
    assert.deepEqual(cap?.['request'].body, { text }, name);
  }
});

test('body: a handler that never reads a small body still gives a capture with it', async () => {
  for (const headers of [{}, { 'content-length': String(Buffer.byteLength(text)) }]) {
    const req = send(headers);
    const { cap } = await run(() => failed(), req);
    assert.deepEqual(cap!['request'].body, { text });
    assert.equal(await req.text(), text, 'the app can still read it');
  }
  const { cap } = await run(() => failed(), new Request('http://w.local/up', { method: 'POST' }));
  assert.deepEqual(cap!['request'].body, { text: '' });
});

test('body: errors, cancel, demand, and the request itself are the original', { timeout: 10_000 }, async () => {
  const boom = new Error('client went away');
  let sent = false;
  const broken = new Request('http://w.local/up', { method: 'POST', duplex: 'half', body: new ReadableStream({
    pull(c) { if (sent) c.error(boom); else { sent = true; c.enqueue(new Uint8Array(1)); } } }) });
  assert.equal((await run((r) => r.text().then(() => failed()), broken)).err, boom);

  const { req, src } = upload(1000, 10);
  const abort = new AbortController();
  const own = new Request(req, { signal: abort.signal, redirect: 'manual', headers: { 'x-a': '1' } });
  Object.defineProperty(own, 'cf', { value: { colo: 'AMS' } });
  const { err } = await run(async (r) => {
    assert.ok(r === own, 'the very object of the caller');
    assert.deepEqual([r.url, r.method, r.redirect, r.duplex, r.headers.get('x-a'), (r as any).cf.colo],
      ['http://w.local/up', 'POST', 'manual', 'half', '1', 'AMS']);
    abort.abort();
    assert.ok(r.signal.aborted);
    return new Response('ok');
  }, own);
  assert.equal(err, undefined);

  const direct = upload(1000, 10);
  await run(async (r) => {
    const reader = r.body!.getReader();
    await reader.read();
    await new Promise((ok) => setTimeout(ok, 5));
    assert.equal(direct.src.pulled, 1, 'a read asked for more than the app did');
    await reader.cancel('enough');
    assert.equal(direct.src.cancelled, 'enough');
    return failed();
  }, direct.req);
  assert.equal(src.cancelled, undefined);
});

/** Calls `fetch` in a handler over a stand-in for the runtime, which keeps its arguments. */
async function outbound(call: (f: typeof fetch) => Promise<Response>, opts: EdgeOptions = {}, pass = false) {
  const real = globalThis.fetch;
  const seen: [Request | string | URL, any][] = [];
  globalThis.fetch = async (...args) => {
    seen.push(args as (typeof seen)[number]);
    return pass ? real(...args) : new Response('{"ok":1}');
  };
  try {
    const { err, cap } = await run(async () => { await call(fetch); return failed(); }, undefined, undefined, opts);
    assert.equal(err, undefined, String(err));
    assert.equal(seen.length, 1);
    return { input: seen[0]![0], init: seen[0]![1], cap };
  } finally {
    globalThis.fetch = real;
  }
}

test('fetch: the runtime gets the very arguments of the app, also options that Request does not know', async () => {
  const { signal } = new AbortController();
  const init = Object.freeze({ method: 'POST', body: '{"a":1}', next: { revalidate: 60 }, cf: { cacheTtl: 5 }, signal, duplex: 'half' }) as RequestInit;
  const req = () => new Request('http://api.local/a', { method: 'PUT', body: 'req', headers: { 'x-a': '1' } });
  const cases: [Request | string | URL, RequestInit | undefined, string, unknown][] = [
    ['http://api.local/a', init, 'POST', { text: '{"a":1}' }],
    [new URL('http://api.local/a'), undefined, 'GET', { text: '' }],
    [req(), undefined, 'PUT', { text: 'req' }],
    [req(), init, 'POST', { text: '{"a":1}' }],
    [req(), { next: { tags: ['t'] } } as RequestInit, 'PUT', { text: 'req' }],
    ['http://api.local/b', req(), 'PUT', { text: 'req' }],
  ];
  for (const [input, options, method, body] of cases) {
    const got = await outbound((f) => (options ? f(input, options) : f(input)));
    assert.ok(got.input === input && got.init === options, 'other arguments');
    for (const one of [input, options]) if (one instanceof Request) assert.equal(one.bodyUsed, false, 'the shim used the body');
    const [effect] = got.cap!['effects'];
    assert.deepEqual([effect.call.http.method, effect.call.http.body], [method, body]);
  }
});

test('fetch: an internal host gets the trace headers, and nothing of the caller changes', async () => {
  const opts = { internalHosts: ['127.0.0.1'] };
  const init = Object.freeze({ method: 'POST', body: 'b', headers: Object.freeze({ 'x-a': '1' }), next: { revalidate: 60 } });
  const req = () => new Request(echoUrl, { method: 'POST', body: 'b', headers: { 'x-a': '1' } });
  const direct = async (f: typeof fetch, ...args: Parameters<typeof fetch>): Promise<Response> => {
    const res = await f(...args);
    const got = await res.clone().json() as Json;
    assert.deepEqual([got['method'], got['body'], got['headers']['x-a']], ['POST', 'b', '1']);
    assert.match(got['headers']['x-reproit-trace'], /^[0-9a-f]{32}$/);
    assert.match(got['headers']['x-reproit-parent'], /^[0-9a-f]{16}$/);
    return res;
  };
  const { init: sent } = await outbound((f) => direct(f, echoUrl, init as RequestInit), opts, true);
  assert.deepEqual([sent.next, init.headers], [{ revalidate: 60 }, { 'x-a': '1' }]);
  for (const args of [[req()], [req(), { next: 1 }], [echoUrl, req()]] as Parameters<typeof fetch>[]) {
    await outbound((f) => direct(f, ...args), opts, true);
    for (const one of args) if (one instanceof Request) assert.equal(one.headers.get('x-reproit-trace'), null);
  }
});

test('fetch: a body that can be read once goes to the runtime unread, and drops the capture', async () => {
  async function* parts() { yield Buffer.from('a'); yield Buffer.from('b'); }
  for (const body of [new Blob(['ab']).stream(), parts()]) {
    const init = { method: 'POST', body, duplex: 'half' } as unknown as RequestInit;
    let got: Json = {};
    const { cap, init: sent } = await outbound(async (f) => {
      const res = await f(echoUrl, init);
      got = await res.clone().json() as Json;
      return res;
    }, {}, true);
    assert.equal(sent, init);
    assert.deepEqual([got['body'], cap], ['ab', undefined]);
  }
});

test('fetch: a large upload is not kept until its reply', async () => {
  const { req } = upload(128, MIB);
  const real = globalThis.fetch;
  const before = buffers();
  let held = 0;
  globalThis.fetch = async (input) => {
    let bytes = 0;
    for await (const c of (input as Request).body!) bytes += c.length;
    held = buffers() - before;
    return Response.json({ bytes });
  };
  try {
    let got: Json = {};
    await run(async () => { got = await (await fetch(req)).json() as Json; return failed(); });
    assert.equal(got['bytes'], 128 * MIB);
    assert.ok(held < 12 * MIB, `${Math.round(held / MIB)} MiB held`);
  } finally {
    globalThis.fetch = real;
  }
});

test('a client that left makes no failure of the abort, but a failed assert stays one', async () => {
  const leaving = (reason?: string) => {
    const client = new AbortController();
    const handler: Handler = async (req) => {
      if (reason) captureNow(reason);
      client.abort();
      req.signal.throwIfAborted();
      return new Response('x');
    };
    return run(handler, new Request('http://w.local/x', { signal: client.signal }));
  };
  const plain = await leaving();
  assert.deepEqual([(plain.err as Error).name, plain.cap], ['AbortError', undefined]);
  const { cap } = await leaving('stale price');
  assert.deepEqual(cap!['outcome'], { status: 499, error: null, capture_reason: 'stale price' });
});
