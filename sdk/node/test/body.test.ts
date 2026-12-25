import assert from 'node:assert/strict';
import http from 'node:http';
import { createRequire } from 'node:module';
import net from 'node:net';
import type { AddressInfo } from 'node:net';
import { after, before, describe, test } from 'node:test';
import express5 from 'express';
import { useFake, type FakeControl, type Json } from './fake.ts';

const fake: FakeControl = await useFake({ mode: 'record' });
const shim = await import('../src/index.ts');
// Express 4 has its own body parser, which refuses a stream that already ended.
const express4 = createRequire(import.meta.url)('express4') as typeof express5;

/** `/json` parses, `/data`, `/iter`, and `/pipe` read by hand, and `/unread` never reads. */
function makeApp(express: typeof express5): http.RequestListener {
  const app = express();
  app.use(shim.expressMiddleware());
  app.all('/json', express.json({ limit: '8mb' }), (req, res) => void res.json({ body: req.body }));
  app.post('/data', (req, res) => {
    const chunks: Buffer[] = [];
    req.on('data', (c: Buffer) => chunks.push(c))
      .on('end', () => res.json({ body: Buffer.concat(chunks).toString() }));
  });
  app.post('/iter', async (req, res) => {
    const chunks: Buffer[] = [];
    for await (const c of req) chunks.push(c as Buffer);
    res.json({ body: Buffer.concat(chunks).toString() });
  });
  app.post('/pipe', (req, res) => void req.pipe(res.type('json')));
  app.post('/unread', (_req, res) => void res.json({ body: 'unread' }));
  app.use(((err, _req, res, _next) => {
    res.status(500).json({ body: (err as Error).message });
  }) as express5.ErrorRequestHandler);
  return app;
}

const head = (method: string, path: string, ...lines: string[]): string =>
  [`${method} ${path} HTTP/1.1`, 'Host: app.test', 'Content-Type: application/json', ...lines, '', '']
    .join('\r\n');
const CHUNKED = 'Transfer-Encoding: chunked';
const chunk = (text: string): string => `${text.length.toString(16)}\r\n${text}\r\n`;
const LAST = '0\r\n\r\n';

/** Writes each part in its own packet and resolves with the JSON bodies of `count` responses. */
function send(port: number, parts: string[], count = 1): Promise<unknown[]> {
  return new Promise((resolve, reject) => {
    const sock = net.connect(port, '127.0.0.1', async () => {
      for (const part of parts) {
        sock.write(part);
        await new Promise((r) => setTimeout(r, 30));
      }
    });
    let got = '';
    sock.setTimeout(5_000, () => sock.destroy(new Error(`timeout after ${JSON.stringify(got)}`)));
    sock.on('error', reject);
    sock.on('data', (d) => {
      got += d.toString();
      const bodies = [...got.matchAll(/\{"body".*?\}(?=HTTP|\r\n|$)/g)].map((m) => m[0]);
      if (bodies.length < count) return;
      sock.destroy();
      resolve(bodies.map((b) => (JSON.parse(b) as Json)['body']));
    });
  });
}

for (const [name, express] of [['express 4', express4], ['express 5', express5]] as const) {
  describe(name, () => {
    let server: http.Server;
    let port = 0;
    before(async () => {
      server = http.createServer(makeApp(express)).listen(0, '127.0.0.1');
      await new Promise((r) => server.once('listening', r));
      port = (server.address() as AddressInfo).port;
    });
    after(() => { server.close(); server.closeAllConnections(); });
    const empty = {};
    const framings: [string, string[]][] = [
      ['content-length 0', [head('POST', '/json', 'Content-Length: 0')]],
      ['content-length 0 on a GET', [head('GET', '/json', 'Content-Length: 0')]],
      ['no chunk, in the packet of the headers', [head('POST', '/json', CHUNKED) + LAST]],
      ['no chunk, in a later packet', [head('POST', '/json', CHUNKED), LAST]],
    ];

    for (const [framing, parts] of framings) {
      test(`an empty body parses: ${framing}`, async () => {
        const starts = fake.of('start').length;
        assert.deepEqual(await send(port, parts), [empty]);
        assert.deepEqual((await fake.frame('start', starts + 1))['req'].body, { text: '' });
      });
    }

    test('an empty chunked body ends for data, async iterator, and pipe readers', async () => {
      for (const path of ['/data', '/iter']) {
        for (const parts of [[head('POST', path, CHUNKED) + LAST], [head('POST', path, CHUNKED), LAST]]) {
          assert.deepEqual(await send(port, parts), [''], path);
        }
      }
      const res = await fetch(`http://127.0.0.1:${port}/pipe`, { method: 'POST', body: '' });
      assert.equal(await res.text(), '');
    });

    test('chunks in later packets reach every reader whole', async () => {
      const text = '{"body":"ab"}';
      const parts = [chunk(text.slice(0, 5)), chunk(text.slice(5)), LAST];
      for (const [path, want] of [['/json', { body: 'ab' }], ['/data', text], ['/iter', text]] as const) {
        assert.deepEqual(await send(port, [head('POST', path, CHUNKED), ...parts]), [want], path);
        assert.deepEqual(await send(port, [head('POST', path, CHUNKED) + parts.join('')]), [want], path);
      }
    });

    test('a second request on the same socket is served after each body shape', async () => {
      const next = head('POST', '/data', 'Content-Length: 2') + 'ok';
      const shapes: string[][] = [
        [head('POST', '/json', 'Content-Length: 0')],
        [head('POST', '/unread', 'Content-Length: 0')],
        [head('POST', '/unread', CHUNKED) + LAST],
        [head('POST', '/unread', CHUNKED), LAST],
        [head('POST', '/unread', CHUNKED), chunk('x'), LAST],
        [head('POST', '/json', CHUNKED), LAST],
      ];
      for (const shape of shapes) {
        const bodies = await send(port, [...shape, next], 2);
        assert.equal(bodies[1], 'ok', JSON.stringify(shape));
      }
      const pipelined = await send(port, [head('POST', '/json', CHUNKED) + LAST + next], 2);
      assert.deepEqual(pipelined, [empty, 'ok']);
    });

    test('a body over the cap passes through whole, and its op is skipped', async () => {
      const big = 'x'.repeat(5 * 1024 * 1024);
      const starts = fake.of('start').length;
      const skips = fake.of('skip').length;
      for (const chunked of [false, true]) {
        const body = chunked ? new Blob([big]).stream() : big;
        const res = await fetch(`http://127.0.0.1:${port}/iter`, { method: 'POST', body, duplex: 'half' });
        assert.equal(((await res.json()) as Json)['body'].length, big.length);
      }
      assert.equal(fake.of('start').length, starts);
      for (const n of [1, 2]) {
        const { op, target, reason } = await fake.frame('skip', skips + n);
        assert.deepEqual([target, reason], ['/iter', 'too_large']);
        assert.ok(fake.of('end').some((e) => e.op === op), 'the op ends');
      }
    });

    test('a client that goes away mid body starts no operation and harms no later one', async () => {
      const starts = fake.of('start').length;
      const sock = net.connect(port, '127.0.0.1');
      sock.write(head('POST', '/json', 'Content-Length: 100') + 'part');
      await new Promise((r) => setTimeout(r, 30));
      sock.destroy();
      const after = await send(port, [head('POST', '/data', 'Content-Length: 2') + 'ok']);
      assert.deepEqual(after, ['ok']);
      assert.equal((await fake.frame('start', starts + 1))['req'].target, '/data');
      assert.equal(fake.of('start').length, starts + 1);
    });
  });
}

after(() => fake.close());
