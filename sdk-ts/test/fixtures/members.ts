// The shape of adoption trial 13 (Fastify and pg). A long-running process
// served `GET /members/does-not-matter` before the failing order, so the
// order's capture holds that request in its prefix. The id parses to null,
// and the app reads `WHERE id = $1` with null, which matches no row. The
// bug: the order INSERT has no currency, and `currency` is NOT NULL, so the
// order fails. The fix adds the currency to the INSERT. The fix is a file
// named `fixed` in the working directory, so replay of the same source runs
// the new code.
import "../../src/register.ts";
import * as reproit from "../../src/index.ts";
import Fastify from "fastify";
import { existsSync } from "node:fs";
import pg from "pg";

const pool = new pg.Pool({ connectionString: process.env.DATABASE_URL, max: 2 });
await pool.query("CREATE TABLE IF NOT EXISTS members (id serial PRIMARY KEY, name text NOT NULL)");
await pool.query(`CREATE TABLE IF NOT EXISTS member_orders (id serial PRIMARY KEY,
  member_id int NOT NULL, total_cents int NOT NULL, currency text NOT NULL)`);

const app = Fastify();
await app.register(reproit.fastify);
app.get("/ready", () => ({ ok: true }));

async function member(id: number | null): Promise<{ id: number; name: string } | undefined> {
  const { rows } = await pool.query<{ id: number; name: string }>("SELECT id, name FROM members WHERE id = $1", [id]);
  return rows[0];
}

app.get("/members/:id", async (request, reply) => {
  const parsed = Number.parseInt((request.params as { id: string }).id, 10);
  const found = await member(Number.isInteger(parsed) ? parsed : null);
  if (!found) return reply.status(404).send({ error: "no such member" });
  return found;
});

app.post("/orders", async (request, reply) => {
  const { member_id, cents, currency } = request.body as { member_id: number; cents: number; currency: string };
  if (!(await member(member_id))) return reply.status(404).send({ error: "no such member" });
  const sql = existsSync("fixed")
    ? "INSERT INTO member_orders (member_id, total_cents, currency) VALUES ($1, $2, $3) RETURNING id"
    : "INSERT INTO member_orders (member_id, total_cents) VALUES ($1, $2) RETURNING id";
  const params = existsSync("fixed") ? [member_id, cents, currency] : [member_id, cents];
  const { rows } = await pool.query<{ id: number }>(sql, params);
  return reply.status(201).send({ id: rows[0]?.id });
});
await app.listen({ port: Number(process.env.PORT ?? "0"), host: "127.0.0.1" });
