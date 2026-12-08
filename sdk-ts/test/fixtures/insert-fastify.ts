// The shape of adoption trial 31 (decision 303): Fastify adds a customer in
// a transaction on a pool client. Another session locks the table, so the
// INSERT waits, and the process is killed. Each fix asks Postgres to end the
// wait, and the app answers 502. `statement-timeout`: the pool config sets
// `statement_timeout`. `lock-timeout`: the transaction sets `lock_timeout`.
import "../../src/register.ts";
import * as reproit from "../../src/index.ts";
import Fastify from "fastify";
import { existsSync } from "node:fs";
import pg from "pg";

const SQL = "INSERT INTO customers (id, email) VALUES ($1, $2) RETURNING id";
const statementTimeout = existsSync("statement-timeout") ? { statement_timeout: 1_000 } : {};
const pool = new pg.Pool({ connectionString: process.env.DATABASE_URL, max: 2, ...statementTimeout });

const app = Fastify();
await app.register(reproit.fastify);
app.get("/ready", () => ({ ok: true, capturing: reproit.capturing() }));
app.post<{ Body: { id: number; email: string } }>("/customers", async (req, reply) => {
  const client = await pool.connect();
  try {
    await client.query("BEGIN");
    if (existsSync("lock-timeout")) await client.query("SET lock_timeout = '1s'");
    const { rows } = await client.query<{ id: string }>(SQL, [req.body.id, req.body.email]);
    await client.query("COMMIT");
    return reply.code(201).send(rows[0]);
  } catch {
    await client.query("ROLLBACK");
    return reply.code(502).send({ ok: false, message: "customer creation failed" });
  } finally {
    client.release();
  }
});
// Seeded replay gets the table from this startup.
await pool.query("CREATE TABLE IF NOT EXISTS customers (id int8 PRIMARY KEY, email text NOT NULL)");
await app.listen({ host: "127.0.0.1", port: Number(process.env.PORT ?? "0") });
