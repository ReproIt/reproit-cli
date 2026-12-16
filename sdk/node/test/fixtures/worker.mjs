// A Cloudflare Worker for the edge golden test. An order whose D1 row has no price fails.
import { withEdgeReproit } from '@reproit/node/edge';

export default {
  fetch: withEdgeReproit(async (req, env) => {
    const order = await req.json();
    const { rate } = await (await fetch(`${env.RATES_URL}/rates`)).json();
    const row = await env.DB.prepare('SELECT price_cents FROM orders WHERE id = ?').bind(order.id).first();
    const cents = row.price_cents.toFixed(0);
    return Response.json({ cents, rate, at: Date.now() });
  }, { service: 'shop', cooldownSecs: 0 }),
};
