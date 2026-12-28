import assert from 'node:assert/strict';
import { AsyncLocalStorage } from 'node:async_hooks';
import { randomUUID } from 'node:crypto';
import http from 'node:http';
import net from 'node:net';
import { after, before, describe, test } from 'node:test';
import { setTimeout as sleep } from 'node:timers/promises';
import { bodyParser } from '@koa/bodyparser';
import type Koa from 'koa';
import { koaBody } from 'koa-body';
import mysql from 'mysql2';
import { useFake, listen, type Json } from './fake.ts';
import { KOAS, serve, type Served } from './koa-apps.ts';

const fake = await useFake({ mode: 'record' });
process.env['REPROIT_INTERNAL_HOSTS'] = '127.0.0.1';
const shim = await import('../src/index.ts');

// An upstream that echoes the headers it got, and a MySQL server that keeps the SQL it got.
const upstream = await serve((req, res) => void res.end(JSON.stringify(req.headers)));
const queries: string[] = [];
const mysqlServer = mysql.createServer((conn) => {
  const c = conn as unknown as Record<string, (...a: unknown[]) => void> & NodeJS.EventEmitter;
  c['serverHandshake']!({ protocolVersion: 10, serverVersion: '8.0.0', connectionId: 1,
    statusFlags: 2, characterSet: 8, capabilityFlags: 0xf7ff,
    // The handshake leaves its packet number behind, which the server must reset itself.
    authCallback: (_: unknown, done: (e: null) => void) => { done(null); c['_resetSequenceId']!(); } });
  c.on('query', (sql: string) => { queries.push(sql); c['writeOk']!(); c['_resetSequenceId']!(); });
  c.on('error', () => {});
});
const sqlServer = (mysqlServer as unknown as { _server: net.Server })._server;
const sqlPort = await listen(sqlServer);
const db = mysql.createPool({ host: '127.0.0.1', port: sqlPort, connectionLimit: 1 }).promise();
after(async () => {
  await db.end();
  sqlServer.close();
  upstream.close();
  fake.close();
});

const viaHttp = (): Promise<Json> => new Promise((resolve) => {
  http.get(upstream.base, (res) => {
    let text = '';
    res.on('data', (d) => (text += d)).on('end', () => resolve(JSON.parse(text) as Json));
  });
});

const seen: Json[] = [];
async function inside(ctx: Koa.Context): Promise<void> {
  const step: Json = { current: ctx.app.currentContext === ctx, before: shim.tagSql('q') };
  await sleep(5);
  step['fetch'] = await (await fetch(upstream.base)).json();
  step['http'] = await viaHttp();
  await db.query(shim.tagSql('SELECT 1'));
  step['made'] = { now: Date.now(), date: new Date().getTime(), random: Math.random(), id: randomUUID() };
  step['after'] = shim.tagSql('q');
  seen.push(step);
}

/** The raw bytes of the request, read the way a proxy route reads them. */
async function rawBody(ctx: Koa.Context): Promise<string> {
  const chunks: Buffer[] = [];
  for await (const c of ctx.req) chunks.push(c as Buffer);
  return Buffer.concat(chunks).toString();
}

function makeApp(KoaClass: typeof Koa, options: object, parser?: 'koa' | 'koa-body'): Koa {
  const app = new (KoaClass as new (o: object) => Koa)(options);
  app.silent = true;
  app.use(shim.koaMiddleware());
  if (parser === 'koa') app.use(bodyParser({ jsonLimit: '8mb' }));
  if (parser === 'koa-body') app.use(koaBody({ multipart: true, jsonLimit: '8mb' }));
  app.use(async (ctx) => {
    if (ctx.path === '/context') await inside(ctx);
    const parsed = (ctx.request as { body?: unknown }).body;
    ctx.body = { body: parser ? parsed ?? null : await rawBody(ctx) };
  });
  return app;
}

/** Sends each part as its own chunk and packet. */
function post(port: number, parts: string[], type = 'application/json'): Promise<Json> {
  return new Promise((resolve, reject) => {
    const req = http.request({ port, host: '127.0.0.1', method: 'POST', path: '/b',
      headers: { 'content-type': type }, agent: false }, (res) => {
      let text = '';
      res.on('data', (d) => (text += d)).on('end', () => resolve({ status: res.statusCode, text }));
    });
    req.on('error', reject);
    void (async () => {
      req.flushHeaders();
      for (const part of parts) { await sleep(10); req.write(part); }
      req.end();
    })();
  });
}

for (const [name, KoaClass] of KOAS) {
  describe(name, () => {
    const apps: Record<string, Served> = {};
    before(async () => {
      apps['raw'] = await serve(makeApp(KoaClass, {}).callback());
      apps['koa'] = await serve(makeApp(KoaClass, {}, 'koa').callback());
      apps['koa-body'] = await serve(makeApp(KoaClass, {}, 'koa-body').callback());
    });
    after(() => { for (const app of Object.values(apps)) app.close(); });

    test('body parsers and stream readers get the whole body, and it is recorded', async () => {
      const big = JSON.stringify({ a: 'x'.repeat(200_000) });
      for (const [kind, app] of Object.entries(apps)) {
        for (const parts of [['{"a":', '[1,2]}'], [big.slice(0, 7), big.slice(7)]]) {
          const starts = fake.of('start').length;
          const res = await post(app.port, parts);
          assert.equal(res['status'], 200, res['text']);
          const want = kind === 'raw' ? parts.join('') : JSON.parse(parts.join(''));
          assert.deepEqual(JSON.parse(res['text']).body, want, kind);
          const start = await fake.frame('start', starts + 1);
          assert.deepEqual(start['req'].body, { text: parts.join('') });
        }
      }
    });

    test('a multipart body and an empty body pass through', async () => {
      const part = '--x\r\nContent-Disposition: form-data; name="n"\r\n\r\n7\r\n--x--\r\n';
      const res = await post(apps['koa-body']!.port, [part], 'multipart/form-data; boundary=x');
      assert.deepEqual(JSON.parse(res['text']).body, { n: '7' });
      for (const app of Object.values(apps)) assert.equal((await post(app.port, []))['status'], 200);
    });

    test('a body over 4 MiB reaches the app whole, and its op is skipped', async () => {
      const big = 'x'.repeat(4 * 1024 * 1024 + 1);
      const [skips, starts] = [fake.of('skip').length, fake.of('start').length];
      const res = await post(apps['raw']!.port, [big]);
      assert.equal(JSON.parse(res['text']).body.length, big.length);
      assert.equal((await fake.frame('skip', skips + 1))['reason'], 'too_large');
      assert.equal(fake.of('start').length, starts);
    });

    test('a client that leaves mid body harms no later request', async () => {
      for (const app of Object.values(apps)) {
        const sock = net.connect(app.port, '127.0.0.1');
        sock.write('POST /b HTTP/1.1\r\nHost: a\r\nContent-Type: application/json\r\n'
          + 'Content-Length: 100\r\n\r\n{"a"');
        await sleep(30);
        const skips = fake.of('skip').length;
        sock.destroy();
        const skip = await fake.frame('skip', skips + 1);
        await sleep(30);
        const ends = fake.of('end').filter((e) => e['op'] === skip['op']);
        assert.deepEqual(ends.map((e) => e['outcome']), [{ status: 499, error: null }]);
        assert.equal((await post(app.port, ['{}']))['status'], 200);
      }
    });

    test('context, tags, trace headers, clock, and random values follow await next()', async () => {
      const own = new AsyncLocalStorage<Koa.Context>();
      for (const options of [{ asyncLocalStorage: true }, { asyncLocalStorage: own }]) {
        const app = await serve(makeApp(KoaClass, options).callback());
        try {
          const [starts, ends] = [fake.of('start').length, fake.of('end').length];
          assert.equal((await fetch(`${app.base}/context`,
            { headers: { 'x-reproit-trace': 'trace-1' } })).status, 200);
          const { op } = await fake.frame('start', starts + 1);
          const step = seen.at(-1)!;
          assert.equal(step['current'], true);
          assert.deepEqual([step['before'], step['after']], [`/*reproit:${op}*/ q`, `/*reproit:${op}*/ q`]);
          assert.equal(queries.at(-1), `/*reproit:${op}*/ SELECT 1`);
          for (const headers of [step['fetch'], step['http']]) {
            assert.deepEqual([headers['x-reproit-op'], headers['x-reproit-trace'],
              headers['x-reproit-parent']], [op, 'trace-1', op]);
          }
          const { ticks } = await fake.frame('end', ends + 1);
          assert.ok(ticks.clock.includes(step['made'].now), 'Date.now');
          assert.ok(ticks.clock.includes(step['made'].date), 'new Date');
          assert.ok(ticks.rand.includes(step['made'].random));
          assert.ok(ticks.uuid.includes(step['made'].id));
        } finally {
          app.close();
        }
      }
      assert.equal(shim.tagSql('q'), 'q', 'nothing leaks out of the requests');
    });
  });
}
