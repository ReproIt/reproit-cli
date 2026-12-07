// The shape of adoption trial 21: customers.ts with Fastify and its pino
// logger. Startup reads the clock: pino stamps each line, and Fastify times
// each route that it adds. Fastify logs `request completed` after the
// SDK's onResponse hook ended the operation, so that clock read comes after
// the end record.
import "../../src/register.ts";
import * as reproit from "../../src/index.ts";
import Fastify from "fastify";
import { existsSync } from "node:fs";
import pg from "pg";
import pino from "pino";

const SQL = "SELECT id FROM customers WHERE email = $1";
const pool = new pg.Pool({ connectionString: process.env.DATABASE_URL, max: 2 });

const app = Fastify({ loggerInstance: pino() });
await app.register(reproit.fastify);
app.get("/ready", () => ({ ok: true, capturing: reproit.capturing() }));
app.get<{ Params: { email: string } }>("/customers/by-email/:email", async (req, reply) => {
  const config = existsSync("fixed")
    ? { text: SQL, values: [req.params.email], query_timeout: 1_000 }
    : { text: SQL, values: [req.params.email] };
  try {
    const { rows } = await pool.query<{ id: string }>(config);
    return rows[0] ? rows[0].id : reply.code(404).send("no such customer");
  } catch {
    return reply.code(423).send("busy, try again");
  }
});
// Not the customers table: the test locks it before the app starts.
await pool.query("SELECT 1");
await app.listen({ host: "127.0.0.1", port: Number(process.env.PORT ?? "0") });
