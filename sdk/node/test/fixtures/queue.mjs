// A queue worker in the shape of a BullMQ, Kafka, or SQS consumer: it takes JSON messages from a
// Redis list, runs two at once, and acknowledges each on another list. The queue has its own
// variable, `QUEUE_URL`, which `reproit proxy` leaves alone. The job uses Postgres and Redis.
import pg from 'pg';
import * as nodeRedis from 'redis';
import { instrumentPg, instrumentRedis, assert, replayJobs, withReproitJob } from '@reproit/node';

instrumentPg(pg);
instrumentRedis(nodeRedis);
const pool = new pg.Pool({ connectionString: process.env.DATABASE_URL });
const cache = await nodeRedis.createClient({ url: process.env.REDIS_URL }).connect();

const charge = withReproitJob('charge', async ({ order }, metadata) => {
  const at = Date.now();
  const { rows } = await pool.query('SELECT price_cents FROM orders WHERE id = $1', [order]);
  const discount = Number(await cache.get(`discount:${order}`));
  const total = Number(rows[0].price_cents.toFixed(0)) - discount;
  assert(total >= 0, 'negative total');
  await pool.query('INSERT INTO charges VALUES ($1, $2, $3)', [order, total, at]);
  return { order, total, attempt: metadata.attempt };
});

await replayJobs();

const consume = async () => {
  const queue = await nodeRedis.createClient({ url: process.env.QUEUE_URL }).connect();
  for (;;) {
    const { id, data } = JSON.parse((await queue.blPop('jobs', 0)).element);
    const state = await charge(data, { id, attempt: 1 }).then(() => 'completed', () => 'failed');
    await queue.lPush('done', `${id}:${state}`);
  }
};
await Promise.all([consume(), consume()]);
