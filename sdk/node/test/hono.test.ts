import assert from 'node:assert/strict';
import { after, test } from 'node:test';
import { Hono } from 'hono';
import { useFake, type Json } from './fake.ts';

const fake = await useFake({ mode: 'record' });
const shim = await import('../src/index.ts');
after(() => fake.close());

function app(errors: boolean): (req: Request) => Promise<Response> {
  const hono = new Hono();
  if (errors) hono.use(shim.honoErrors());
  hono.get('/ok', (c) => c.text('ok'));
  hono.get('/bug', () => { throw new TypeError('no total'); });
  const orders = new Hono();
  orders.onError((_err, c) => c.json({ error: 'order failed' }, 500));
  orders.get('/bug', () => { throw new RangeError('bad quantity'); });
  hono.route('/orders', orders);
  return shim.withReproit((req: Request) => hono.fetch(req));
}

async function outcome(handler: (req: Request) => Promise<Response>, path: string): Promise<Json> {
  const n = fake.of('end').length;
  const res = await handler(new Request(`http://app.local${path}`));
  const end = await fake.frame('end', n + 1);
  assert.equal(end.outcome.status, res.status);
  return { status: res.status, body: await res.text(), kind: end.outcome.error?.kind ?? null };
}

test('honoErrors: the capture holds the error that Hono answered', async () => {
  const handler = app(true);
  assert.deepEqual(await outcome(handler, '/bug'),
    { status: 500, body: 'Internal Server Error', kind: 'TypeError' });
  assert.deepEqual(await outcome(handler, '/orders/bug'),
    { status: 500, body: '{"error":"order failed"}', kind: 'RangeError' });
  assert.deepEqual(await outcome(handler, '/ok'), { status: 200, body: 'ok', kind: null });
});

test('without honoErrors, only the status is known', async () => {
  assert.deepEqual(await outcome(app(false), '/bug'),
    { status: 500, body: 'Internal Server Error', kind: null });
});
