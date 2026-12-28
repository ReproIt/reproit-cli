import assert from 'node:assert/strict';
import { Readable } from 'node:stream';
import { after, before, describe, test } from 'node:test';
import { setTimeout as sleep } from 'node:timers/promises';
import type Koa from 'koa';
import { useFake, type Json } from './fake.ts';
import { KOAS, read, serve, type Served } from './koa-apps.ts';
import { leave } from './abort-apps.ts';

const fake = await useFake({ mode: 'record', capture: true });
const shim = await import('../src/index.ts');
after(() => fake.close());

const thrown: unknown[] = [];
const boom = (): never => {
  const err = new TypeError('boom');
  thrown.push(err);
  throw err;
};
const failing = new Readable({ read() {} });

const ROUTES: Record<string, (ctx: Koa.Context) => unknown> = {
  '/throw': boom,
  '/throw-string': () => { throw 'plain'; },
  '/404': (ctx) => ctx.throw(404, 'no such order'),
  '/expose': (ctx) => ctx.throw(422, 'bad input'),
  '/500': (ctx) => ctx.throw(500, 'shown', { expose: true }),
  '/string': (ctx) => { ctx.body = 'héllo'; },
  '/buffer': (ctx) => { ctx.body = Buffer.from([0, 255, 1]); },
  '/stream': (ctx) => { ctx.body = Readable.from([Buffer.from('a'), Buffer.from('b')]); },
  '/json': (ctx) => { ctx.status = 201; ctx.body = { n: 1 }; },
  '/null': (ctx) => { ctx.body = null; },
  '/null-200': (ctx) => { ctx.status = 200; ctx.body = null; },
  '/empty': () => {},
  '/304': (ctx) => { ctx.body = 'stale'; ctx.status = 304; },
  '/raw': (ctx) => { ctx.respond = false; ctx.res.writeHead(202); ctx.res.write('r'); ctx.res.end('aw'); },
  '/raw-after-end': (ctx) => { ctx.respond = false; ctx.res.on('error', () => {}); ctx.res.end('a'); ctx.res.write('b'); },
  '/stream-fails': (ctx) => {
    ctx.body = new Readable({ read() { this.destroy(new RangeError('source broke')); } });
  },
  '/stream-fails-late': (ctx) => {
    let sent = false;
    ctx.body = new Readable({ read() {
      if (sent) return;
      sent = true;
      this.push('part');
      setTimeout(() => this.destroy(new RangeError('source broke late')), 30);
    } });
  },
  '/hang': () => new Promise(() => {}),
  '/part': (ctx) => { ctx.body = failing; failing.push('a'); },
};
const route = async (ctx: Koa.Context): Promise<void> => void await ROUTES[ctx.path]?.(ctx);

/** The app error middleware of each style, mounted where an app has its own. */
type Style = 'none' | 'silent' | 'reports' | 'marked' | 'wraps';
function makeApp(KoaClass: typeof Koa, style: Style, shimmed: boolean, events: unknown[]): Koa {
  const app = new KoaClass();
  app.on('error', (err) => events.push(err));
  if (shimmed) app.use(shim.koaMiddleware());
  if (style !== 'none') {
    app.use(async (ctx, next) => {
      try {
        await next();
      } catch (err) {
        if (style === 'wraps') throw new RangeError('wrapped', { cause: err });
        ctx.status = (err as { status?: number }).status ?? 500;
        ctx.body = { failed: true };
        if (style === 'reports') ctx.app.emit('error', err, ctx);
      }
    });
  }
  if (style === 'marked' && shimmed) app.use(shim.koaErrors());
  app.use(route);
  return app;
}

/** The `end` of the request that `run` sends. */
async function ended(run: () => Promise<unknown>): Promise<Json> {
  const ends = fake.of('end').length;
  await run();
  return (await fake.frame('end', ends + 1))['outcome'];
}
const bytes = (body: Json): Buffer =>
  body['b64'] === undefined ? Buffer.from(body['text']) : Buffer.from(body['b64'], 'base64');

for (const [name, KoaClass] of KOAS) {
  describe(name, () => {
    const apps = new Map<string, Served & { events: unknown[] }>();
    before(async () => {
      for (const style of ['none', 'silent', 'reports', 'marked', 'wraps'] as Style[]) {
        for (const shimmed of [true, false]) {
          const events: unknown[] = [];
          const app = makeApp(KoaClass, style, shimmed, events);
          apps.set(`${style} ${shimmed}`, { ...await serve(app.callback()), events });
        }
      }
    });
    after(() => { for (const app of apps.values()) app.close(); });
    const app = (style: Style, shimmed = true) => apps.get(`${style} ${shimmed}`)!;

    /** Sends the same request to the app with and without the shim. Both must give the client the
     *  same answer and the app the same error events. Returns the recorded outcome. */
    async function same(style: Style, path: string, method = 'GET'): Promise<Json> {
      let got: Awaited<ReturnType<typeof read>> | undefined;
      const [with_, without] = [app(style), app(style, false)];
      const seen = [with_.events.length, without.events.length];
      const outcome = await ended(async () => { got = await read(with_.port, path, method); });
      assert.deepEqual(got, await read(without.port, path, method), `${style} ${path}`);
      const kinds = (list: unknown[], from: number) => list.slice(from).map((e) => String(e));
      assert.deepEqual(kinds(with_.events, seen[0]!), kinds(without.events, seen[1]!));
      assert.equal(outcome['status'], got!.status);
      assert.equal(outcome['response'].status, got!.status);
      assert.deepEqual(bytes(outcome['response'].body), got!.body, `${style} ${path}`);
      return outcome;
    }

    test('a thrown error is recorded with its stack, and the same object goes on', async () => {
      const outcome = await same('none', '/throw');
      assert.equal(outcome['error'].kind, 'TypeError');
      assert.equal(outcome['error'].message, 'boom');
      assert.match(outcome['error'].frame, /^test\/koa\.test\.ts:\d+$/);
      assert.equal(app('none').events.at(-1), thrown.at(-2), 'the very object that was thrown');
      const string = await same('none', '/throw-string');
      assert.deepEqual(string['error'], { kind: 'string', message: 'plain', frame: null });
    });

    test('an error that app middleware catches is recorded when it reports or is marked', async () => {
      for (const style of ['reports', 'marked'] as const) {
        const outcome = await same(style, '/throw');
        assert.equal(outcome['status'], 500);
        assert.deepEqual([outcome['error'].kind, outcome['error'].message], ['TypeError', 'boom']);
        assert.match(outcome['error'].frame, /koa\.test\.ts/);
      }
      const silent = await same('silent', '/throw');
      assert.deepEqual([silent['status'], silent['error']], [500, null]);
      const wrapped = await same('wraps', '/throw');
      assert.equal(wrapped['error'].kind, 'RangeError');
    });

    test('a 4xx and an exposed error are handled, and a 5xx stays a failure', async () => {
      for (const style of ['none', 'silent', 'reports', 'marked'] as const) {
        for (const [path, status] of [['/404', 404], ['/expose', 422]] as const) {
          const outcome = await same(style, path);
          assert.deepEqual([outcome['status'], outcome['error']], [status, null], `${style} ${path}`);
        }
      }
      assert.equal((await same('none', '/500'))['error'].message, 'shown');
    });

    test('each kind of body is recorded as the client got it', async () => {
      const paths = ['/string', '/buffer', '/stream', '/json', '/null', '/null-200', '/empty', '/304',
        '/raw', '/raw-after-end'];
      for (const path of paths) await same('none', path);
      for (const path of ['/string', '/buffer', '/stream', '/json', '/empty', '/raw', '/throw']) {
        const outcome = await same('none', path, 'HEAD');
        assert.deepEqual(bytes(outcome['response'].body), Buffer.alloc(0), path);
      }
      const json = await ended(() => read(app('none').port, '/json'));
      assert.equal(Object.fromEntries(json['response'].headers)['content-type'],
        'application/json; charset=utf-8');
    });

    test('a body stream that fails before the head is a 500 with its error', async () => {
      // Koa 2 answers 500. Koa 3 resets the connection, also without the shim.
      const client = (port: number) =>
        read(port, '/stream-fails').then((r) => r.status, (e: { code: string }) => e.code);
      let got: unknown;
      const outcome = await ended(async () => { got = await client(app('none').port); });
      assert.equal(got, await client(app('none', false).port));
      assert.equal(got, name === 'koa 2' ? 500 : 'ECONNRESET');
      assert.deepEqual([outcome['status'], outcome['error'].message], [500, 'source broke']);
    });

    test('a body stream that fails after the head is a failure, also when the client leaves', async () => {
      const outcome = await ended(() => leave(app('none').port, '/stream-fails-late', () => sleep(150)));
      assert.deepEqual([outcome['status'], outcome['error']?.message], [500, 'source broke late']);
      assert.equal(outcome['response'], undefined);
    });

    test('a client that leaves ends its op with 499 and no error', async () => {
      for (const style of ['none', 'marked'] as const) {
        for (const path of ['/hang', '/part']) {
          const gone = () => fake.frame('start', fake.of('start').length + 1).then(() => sleep(50));
          const outcome = await ended(() => leave(app(style).port, path, gone));
          assert.deepEqual(outcome, { status: 499, error: null }, `${style} ${path}`);
          await sleep(20);
        }
      }
    });
  });
}
