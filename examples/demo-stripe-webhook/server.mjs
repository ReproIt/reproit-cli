// A Stripe webhook handler. On `customer.subscription.updated` with a price change, it bills
// the proration for the rest of the period as a Stripe invoice item. Stripe delivers webhooks at
// least once, so the same event can arrive twice.
import { serve } from '@hono/node-server';
import { Hono } from 'hono';
import pg from 'pg';
import { assert, env, instrumentPg, withReproit } from '@reproit/node';

instrumentPg(pg);
const pool = new pg.Pool({ connectionString: process.env.DATABASE_URL, max: 4 });

async function stripe(path, form) {
  const api = env('STRIPE_API') ?? 'https://api.stripe.com';
  const res = await fetch(`${api}${path}`, {
    method: 'POST',
    headers: {
      authorization: `Bearer ${env('STRIPE_SECRET_KEY') ?? 'sk_test_placeholder'}`,
      'content-type': 'application/x-www-form-urlencoded',
    },
    body: new URLSearchParams(form),
  });
  if (!res.ok) throw new Error(`Stripe ${path} answered ${res.status}`);
  return res.json();
}

// The unused part of the period, billed at the new price minus the old price.
function proration(event) {
  const sub = event.data.object;
  const oldPrice = event.data.previous_attributes?.items?.data?.[0]?.price;
  const newPrice = sub.items.data[0].price;
  if (!oldPrice || oldPrice.unit_amount === newPrice.unit_amount) return null;
  const left = (sub.current_period_end - event.created) / (sub.current_period_end - sub.current_period_start);
  return {
    customer: sub.customer, subscription: sub.id, currency: sub.currency,
    amount: String(Math.round((newPrice.unit_amount - oldPrice.unit_amount) * left)),
    description: `Proration ${oldPrice.id} to ${newPrice.id}`,
  };
}

const app = new Hono();
app.post('/webhooks/stripe', async (c) => {
  const event = await c.req.json();
  if (event.type !== 'customer.subscription.updated') return c.json({ received: true });
  const item = proration(event);
  if (!item) return c.json({ received: true });

  const invoiceItem = await stripe('/v1/invoiceitems', item);
  // Mark the event only after Stripe accepted the item, so a failed call is retried.
  const { rows } = await pool.query(
    'INSERT INTO stripe_events (id) VALUES ($1) ON CONFLICT (id) DO NOTHING RETURNING id', [event.id]);
  assert(rows.length === 1, `event ${event.id} billed twice: ${invoiceItem.id} is a second charge`);

  return c.json({ received: true, invoice_item: invoiceItem.id, amount: Number(item.amount) });
});

serve({ fetch: withReproit(app.fetch), port: Number(process.env.PORT), hostname: '127.0.0.1' });
