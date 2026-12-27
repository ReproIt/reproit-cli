import assert from 'node:assert/strict';
import http from 'node:http';
import { after, test } from 'node:test';
import { setTimeout as sleep } from 'node:timers/promises';
import { useFake, type Json } from './fake.ts';

const fake = await useFake({ mode: 'record' });
const { leave, startApps } = await import('./abort-apps.ts');
const { ports, close } = await startApps();
const apps = Object.entries(ports);
const GONE = { status: 499, error: null };
after(() => { close(); fake.close(); });

/** The outcome of the op that `run` starts. */
async function outcome(run: () => Promise<unknown>): Promise<Json> {
  const [starts, ends] = [fake.of('start').length, fake.of('end').length];
  await run();
  const end = await fake.frame('end', ends + 1);
  assert.equal(end.op, fake.of('start')[starts]!.op);
  return end.outcome;
}

test('a client that leaves before the answer is complete ends its op with 499', async () => {
  for (const capture of [false, true]) {
    fake.opts.capture = capture;
    for (const [name, port] of apps) {
      const started = () => fake.frame('start', fake.of('start').length + 1).then(() => sleep(50));
      assert.deepEqual(await outcome(() => leave(port, '/hang', started)), GONE, `${name} /hang`);
      // The web handler is done when it returns, unless the engine wants the response too.
      if (name === 'web' && !capture) continue;
      assert.deepEqual(await outcome(() => leave(port, '/part', started)), GONE, `${name} /part`);
    }
  }
  fake.opts.capture = false;
});

test('a client that leaves while the engine still answers start leaves no op open', async () => {
  fake.opts.startDelayMs = 150;
  for (const [name, port] of apps) {
    const started = () => fake.frame('start', fake.of('start').length + 1);
    assert.deepEqual(await outcome(() => leave(port, '/hang', started)), GONE, name);
  }
  fake.opts.startDelayMs = 0;
});

test('a failure of the app stays a failure when the answer is cut', async () => {
  for (const [name, port] of apps) {
    const started = () => fake.frame('start', fake.of('start').length + 1).then(() => sleep(50));
    const marked = await outcome(() => leave(port, '/marked', started));
    assert.deepEqual(marked, { ...GONE, capture_reason: 'stale price' }, name);
  }
  const wait = () => new Promise(() => {});
  const cut = await outcome(() => leave(ports.express, '/cut', wait));
  assert.deepEqual([cut.status, cut.error?.kind], [500, 'TypeError']);
  const part = await outcome(() => leave(ports.express, '/part500', () => sleep(100)));
  assert.deepEqual(part, { status: 500, error: null });
  fake.opts.capture = true;
  const stream = await outcome(() => leave(ports.web, '/cut', wait));
  assert.deepEqual([stream.status, stream.error?.kind, stream.response], [500, 'TypeError', undefined]);
  fake.opts.capture = false;
});

test('complete answers keep their status on one keep-alive connection', async () => {
  const agent = new http.Agent({ keepAlive: true, maxSockets: 1 });
  const sockets = new Set<unknown>();
  const get = (port: number, path: string, method = 'GET') => new Promise<void>((resolve, reject) => {
    http.request({ port, path, method, host: '127.0.0.1', agent }, (r) => r.resume().on('end', resolve))
      .on('socket', (s) => sockets.add(s)).on('error', reject).end();
  });
  for (const [name, port] of apps) {
    sockets.clear();
    for (const [path, status] of [['/ok', 200], ['/stream', 200], ['/204', 204], ['/304', 304]] as const) {
      assert.deepEqual(await outcome(() => get(port, path)), { status, error: null }, `${name} ${path}`);
    }
    // The routing of the web app does not depend on the method, as in Next.js.
    assert.deepEqual(await outcome(() => get(port, '/ok', 'HEAD')), { status: 200, error: null }, name);
    assert.equal(sockets.size, 1, name);
  }
  agent.destroy();
  await sleep(50);
  assert.equal(fake.of('end').length, fake.of('start').length, 'each op ends once');
});
