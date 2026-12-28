// The shape of Strapi: Koa 2, koa-body, Knex on `pg`, and an error middleware that catches all.
import { createRequire } from 'node:module';
import pg from 'pg';
import knex from 'knex';
import { Redis } from 'ioredis';
import { koaBody } from 'koa-body';
import { instrumentPg, instrumentRedis, koaErrors, koaMiddleware } from '@reproit/node';

const Koa = createRequire(import.meta.url)('koa2');
instrumentPg(pg);
instrumentRedis(Redis);
const db = knex({ client: 'pg', connection: process.env.DATABASE_URL, pool: { min: 0, max: 4 } });
const redis = new Redis(process.env.REDIS_URL);
if (process.env.REPROIT_MODE !== 'replay') await db.raw('SELECT 1'); // a warmup at startup

const app = new Koa();
app.use(koaMiddleware());
app.use(async (ctx, next) => {
  try {
    await next();
  } catch (error) {
    ctx.status = 500;
    ctx.body = { error: 'Internal Server Error' }; // no rethrow and no event
  }
});
app.use(koaErrors());
app.use(koaBody());
app.use(async (ctx) => {
  const { id } = ctx.request.body;
  const started = new Date();
  const order = await db('orders').where({ id }).first();
  const discount = await redis.get(`discount:${id}`);
  await new Promise((r) => setTimeout(r, 100)); // two requests overlap here
  await db('audits').insert({ order_id: id, at: started });
  ctx.body = { total: order.price_cents.toFixed(0), discount };
});
app.listen(process.env.PORT || 3000);
