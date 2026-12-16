// checkout-api: takes the Stripe `checkout.session.completed` webhook, loads the order, makes the
// webhook idempotent in Redis, and asks billing-svc for the invoice.
import { serve } from '@hono/node-server';
import { Hono } from 'hono';
import pg from 'pg';
import { createClient } from 'redis';
import { instrumentPg, withReproit } from '@reproit/node';

instrumentPg(pg);
const pool = new pg.Pool({ connectionString: process.env.DATABASE_URL, max: 4 });
const redis = createClient({ url: process.env.REDIS_URL });
await redis.connect();
const billing = process.env.BILLING_URL ?? 'http://127.0.0.1:8102';

const app = new Hono();
app.post('/webhooks/stripe', async (c) => {
  const event = await c.req.json();
  if (event.type !== 'checkout.session.completed') return c.json({ ignored: event.type });
  const orderId = Number(event.data.object.metadata.order_id);
  const { rows } = await pool.query(
    'SELECT id, customer_id, total_cents, currency FROM orders WHERE id = $1', [orderId]);
  if (rows.length === 0) return c.json({ error: 'unknown order' }, 404);
  const order = rows[0];
  const first = await redis.set(`stripe:event:${event.id}`, '1', { NX: true, EX: 86400 });
  if (first === null) return c.json({ duplicate: event.id });
  const res = await fetch(`${billing}/invoices`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({
      order_id: order.id, customer: order.customer_id,
      total_cents: order.total_cents, currency: order.currency,
    }),
  });
  if (!res.ok) return c.json({ error: `billing-svc answered ${res.status}` }, 500);
  const invoice = await res.json();
  // billing-svc can answer 200 with bad data. The failure shows here, one service downstream.
  if (invoice.amount_cents < 0) return c.json({ error: 'billing-svc sent a negative amount' }, 500);
  return c.json({ invoice });
});

serve({ fetch: withReproit(app.fetch), port: Number(process.env.PORT), hostname: '127.0.0.1' });
