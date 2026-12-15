// Example app for the golden test. `reproit init -- node app.mjs` runs this file.
import express from 'express';
import pg from 'pg';
import { createClient } from 'redis';
import { env, expressErrors, expressMiddleware, tagSql } from '@reproit/node';

const pool = new pg.Pool({ connectionString: process.env.DATABASE_URL, max: 2 });
const redis = createClient({ url: process.env.REDIS_URL });
await redis.connect();

const app = express();
app.use(expressMiddleware());
app.get('/orders/:id', async (req, res) => {
  const requestId = crypto.randomUUID();
  const at = Date.now();
  const { rows } = await pool.query(
    tagSql('SELECT id, item, price_cents FROM orders WHERE id = $1'), [req.params.id]);
  const row = rows[0];
  const discount = Number((await redis.get(`discount:${req.params.id}`)) ?? 0);
  const { rate } = await (await fetch(`${env('MOCK_URL')}/rates`)).json();
  const cents = row.price_cents.toFixed(0);
  res.json({ requestId, at, item: row.item, cents, discount, rate });
});
app.use(expressErrors());
app.listen(Number(process.env.PORT), '127.0.0.1');
