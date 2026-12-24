// Concurrency example for the tests. Each request runs overlapping Postgres queries through pg,
// Drizzle, Prisma's adapter, pg-cursor, and pg-query-stream, and then fails. `NO_TAG=1` turns
// the auto-tagger off.
import express from 'express';
import pg from 'pg';
import { drizzle } from 'drizzle-orm/node-postgres';
import { sql } from 'drizzle-orm';
import { PrismaPg } from '@prisma/adapter-pg';
import Cursor from 'pg-cursor';
import QueryStream from 'pg-query-stream';
import { expressErrors, expressMiddleware, instrumentPg } from '@reproit/node';

if (!process.env.NO_TAG) instrumentPg(pg);
const pool = new pg.Pool({ connectionString: process.env.DATABASE_URL, max: 8 });
const db = drizzle(pool);
const waiting = [];

// A class-based config with `text` as a getter, as `sql-template-strings` makes.
class Statement {
  constructor(id) {
    this.id = id;
    this.values = [id];
  }
  get text() {
    return `SELECT pg_sleep(0.1)::text, $1::int, 'mark${this.id}'`;
  }
}

const app = express();
app.use(expressMiddleware());
app.get('/o/:id', async (req, res) => {
  const id = Number(req.params.id);
  // A barrier: no request queries before both have started, so the two operations overlap.
  await new Promise((go) => {
    waiting.push(go);
    if (waiting.length >= (process.env.SOLO ? 1 : 2)) waiting.forEach((f) => f());
  });
  const adapter = await new PrismaPg(pool).connect();
  // Prisma's adapter has no type for the `void` that pg_sleep returns, so the query casts it.
  const prisma = { sql: `SELECT pg_sleep(0.1)::text, 'mark${id}'`, args: [], argTypes: [] };
  // Submitted query objects: the tagger must tag them in place.
  const viaCursor = async () => {
    const client = await pool.connect();
    const cursor = client.query(new Cursor(`SELECT pg_sleep(0.1)::text, 'mark${id}'`));
    await cursor.read(10);
    await cursor.close();
    client.release();
  };
  const viaStream = async () => {
    const client = await pool.connect();
    const stream = client.query(new QueryStream(`SELECT pg_sleep(0.1)::text, 'mark${id}'`));
    for await (const _ of stream);
    client.release();
  };
  // Named statements, whose text is the same in every request. The config is frozen, as a shared
  // constant can be.
  const text = "SELECT pg_sleep(0.1)::text, $1::text AS named";
  const values = [`param${id}`];
  await Promise.all([
    pool.query(Object.freeze({ name: 'by-config', text, values })),
    new Promise((done, fail) => {
      const query = new pg.Query({ name: 'by-query', text, values });
      query.on('end', done).on('error', fail);
      pool.connect().then((c) => c.query(query).on('end', () => c.release()), fail);
    }),
    viaCursor(),
    pool.query(new Statement(id)),
    viaStream(),
    adapter.queryRaw(prisma),
    pool.query(`SELECT pg_sleep(0.3), $1::int, 'mark${id}'`, [id]),
    db.execute(sql`SELECT pg_sleep(0.2), ${id}::int, ${sql.raw(`'mark${id}'`)}`),
  ]);
  await adapter.dispose();
  throw new Error(`boom ${id}`);
});
app.use(expressErrors());
app.listen(Number(process.env.PORT), '127.0.0.1');
