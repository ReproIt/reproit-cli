import http from 'node:http';
import { setTimeout as sleep } from 'node:timers/promises';
import express from 'express';
import Fastify from 'fastify';
import { respond, toRequest } from '../src/edge-run.ts';
import * as shim from '../src/index.ts';
import { listen } from './fake.ts';

/** The routes of each app: `/hang` never answers, `/part` sends a part of its body and stops,
 *  `/marked` hangs after `captureNow`, and `/cut` fails after its headers went out. The others end. */
async function expressApp(): Promise<http.Server> {
  const app = express();
  app.use(shim.expressMiddleware());
  app.get('/hang', () => {});
  app.get('/part', (_q, r) => { r.write('a'); });
  app.get('/marked', () => shim.captureNow('stale price'));
  app.get('/cut', async (_q, r) => { r.write('a'); await sleep(20); throw new TypeError('late'); });
  app.get('/part500', (_q, r) => { r.status(500).write('a'); });
  app.get('/ok', (_q, r) => { r.json({ n: 1 }); });
  app.get('/stream', async (_q, r) => { r.write('a'); await sleep(20); r.end('b'); });
  app.get('/204', (_q, r) => { r.status(204).end(); });
  app.get('/304', (_q, r) => { r.status(304).end(); });
  app.use(shim.expressErrors());
  app.use(((_e, req, _r, _n) => { req.socket.destroy(); }) as express.ErrorRequestHandler);
  return http.createServer(app);
}

async function fastifyApp(): Promise<http.Server> {
  const app = Fastify();
  await app.register(shim.fastifyPlugin);
  app.get('/hang', () => new Promise(() => {}));
  app.get('/part', (_q, r) => { r.hijack(); r.raw.write('a'); });
  app.get('/marked', () => { shim.captureNow('stale price'); return new Promise(() => {}); });
  app.get('/ok', async () => ({ n: 1 }));
  app.get('/stream', async (_q, r) => { r.hijack(); r.raw.write('a'); await sleep(20); r.raw.end('b'); });
  app.get('/204', (_q, r) => r.code(204).send());
  app.get('/304', (_q, r) => r.code(304).send());
  await app.ready();
  return app.server;
}

async function webApp(): Promise<http.Server> {
  const enc = new TextEncoder();
  const body = (end?: string) => new ReadableStream({ async start(c) {
    c.enqueue(enc.encode('a'));
    if (end === undefined) return;
    await sleep(20);
    if (end === 'fail') return c.error(new TypeError('late'));
    c.enqueue(enc.encode(end));
    c.close();
  } });
  const routes: Record<string, () => Response | Promise<Response>> = {
    '/hang': () => new Promise(() => {}),
    '/part': () => new Response(body()),
    '/marked': () => { shim.captureNow('stale price'); return new Promise(() => {}); },
    '/cut': () => new Response(body('fail')),
    '/ok': () => Response.json({ n: 1 }),
    '/stream': () => new Response(body('b')),
    '/204': () => new Response(null, { status: 204 }),
    '/304': () => new Response(null, { status: 304 }),
  };
  const handle = shim.withReproit((req: Request) => routes[new URL(req.url).pathname]!());
  return http.createServer((req, res) => {
    handle(toRequest(req, res)).then((out) => respond(res, out)).catch(() => res.destroy());
  });
}

export async function startApps() {
  const servers = { express: await expressApp(), fastify: await fastifyApp(), web: await webApp() };
  const entries = Object.entries(servers).map(async ([name, s]) => [name, await listen(s)] as const);
  const ports = Object.fromEntries(await Promise.all(entries)) as Record<keyof typeof servers, number>;
  const close = (): void => { for (const s of Object.values(servers)) { s.close(); s.closeAllConnections(); } };
  return { ports, close };
}

/** Sends a request and leaves when `gone` resolves. The result settles when the socket is closed. */
export function leave(port: number, path: string, gone: () => Promise<unknown>, op = 'op-1'): Promise<void> {
  return new Promise((resolve) => {
    const req = http.get({ port, path, host: '127.0.0.1', agent: false, headers: { 'x-reproit-op': op } });
    req.on('error', () => {}).on('response', (r) => r.on('error', () => {}).resume());
    req.on('close', () => resolve());
    void gone().then(() => req.destroy());
  });
}
