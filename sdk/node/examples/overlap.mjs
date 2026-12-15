// Concurrency example for the tests. Each request runs two overlapping Postgres queries, one
// through pg and one through Drizzle, and then fails. `NO_TAG=1` turns the auto-tagger off.
import express from 'express';
import pg from 'pg';
import { drizzle } from 'drizzle-orm/node-postgres';
import { sql } from 'drizzle-orm';
import { PrismaPg } from '@prisma/adapter-pg';
import { expressErrors, expressMiddleware, instrumentPg } from '@reproit/node';

if (!process.env.NO_TAG) instrumentPg(pg);
const pool = new pg.Pool({ connectionString: process.env.DATABASE_URL, max: 8 });
const db = drizzle(pool);
const waiting = [];

const app = express();
app.use(expressMiddleware());
app.get('/o/:id', async (req, res) => {
  const id = Number(req.params.id);
  // A barrier: no request queries before both have started, so the two operations overlap.
  await new Promise((go) => {
    waiting.push(go);
    if (waiting.length >= 2) waiting.forEach((f) => f());
  });
  const adapter = await new PrismaPg(pool).connect();
  // Prisma's adapter has no type for the `void` that pg_sleep returns, so the query casts it.
  const prisma = { sql: `SELECT pg_sleep(0.1)::text, 'mark${id}'`, args: [], argTypes: [] };
  await Promise.all([
    adapter.queryRaw(prisma),
    pool.query(`SELECT pg_sleep(0.3), $1::int, 'mark${id}'`, [id]),
    db.execute(sql`SELECT pg_sleep(0.2), ${id}::int, ${sql.raw(`'mark${id}'`)}`),
  ]);
  await adapter.dispose();
  throw new Error(`boom ${id}`);
});
app.use(expressErrors());
app.listen(Number(process.env.PORT), '127.0.0.1');
