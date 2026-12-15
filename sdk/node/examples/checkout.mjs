// Concurrency example for the tests, in the shape of a staging checkout service. `/health`
// reads Postgres and Redis. Each checkout waits for a second one, so the two overlap, then uses
// Redis through a node-redis client, a node-redis pool, and ioredis, reads Postgres, and fails.
// `NO_REDIS_TAG=1` turns the Redis tagger off.
import express from 'express';
import pg from 'pg';
import * as nodeRedis from 'redis';
import Redis from 'ioredis';
import { expressErrors, expressMiddleware, instrumentPg, instrumentRedis } from '@reproit/node';

instrumentPg(pg);
if (!process.env.NO_REDIS_TAG) {
  instrumentRedis(nodeRedis);
  instrumentRedis(Redis);
}
const url = process.env.REDIS_URL;
const pool = new pg.Pool({ connectionString: process.env.DATABASE_URL, max: 5 });
const client = await nodeRedis.createClient({ url }).connect();
const redisPool = await nodeRedis.createClientPool({ url }, { minimum: 1, maximum: 2 }).connect();
const io = new Redis(url);
await new Promise((ready) => io.once('ready', ready));
let waiting = [];

const app = express();
app.use(expressMiddleware());
app.get('/health', async (_req, res) => {
  await pool.query('SELECT 1');
  const flags = await Promise.all([client.get('maintenance'), io.get('maintenance')]);
  res.json({ ok: true, maintenance: flags.includes('1') });
});
app.get('/checkout/:n', async (req) => {
  const n = req.params.n;
  await new Promise((go) => {
    waiting.push(go);
    if (waiting.length < 2) return;
    waiting.forEach((f) => f());
    waiting = [];
  });
  await Promise.all([client.incr(`rl:${n}`), io.set(`cart:${n}`, `mark${n}`)]);
  await redisPool.get(`cart:${n}`);
  await pool.query('SELECT pg_sleep(0.05)');
  const { rows } = await pool.query('SELECT NULL::int AS price_cents');
  return rows[0].price_cents.toFixed(0);
});
app.use(expressErrors());
app.listen(Number(process.env.PORT), '127.0.0.1');
