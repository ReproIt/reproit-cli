// The shape of adoption trial 27 (pg, decision 293). POST /signup/unique and
// /signup/plain insert a customer and read it back. The planted bug: the read asks for
// the next id, so it misses and the request fails. `fixed` in the working
// directory reads by email. `signup_unique` has a UNIQUE email, and
// `signup_plain` has a plain email column. Each mask is longer than its
// column allows (decision 296).
import "../../src/register.ts";
import * as reproit from "../../src/index.ts";
import express from "express";
import { existsSync } from "node:fs";
import pg from "pg";

const pool = new pg.Pool({ connectionString: process.env.DATABASE_URL, max: 2 });
for (const [table, unique] of [["signup_unique", " UNIQUE"], ["signup_plain", ""]]) {
  await pool.query(`CREATE TABLE IF NOT EXISTS ${table} (id bigserial PRIMARY KEY, name varchar(20) NOT NULL, email varchar(40) NOT NULL${unique})`);
}

const app = express();
app.use(reproit.express());
app.use(express.json());
app.get("/ready", (_req, res) => {
  res.send("ready");
});
async function signup(table: string, body: unknown): Promise<{ id: string } | undefined> {
  const { name, email } = body as { name: string; email: string };
  const made = await pool.query<{ id: string }>(`INSERT INTO ${table} (name, email) VALUES ($1, $2) RETURNING id`, [name, email]);
  const id = Number(made.rows[0]?.id);
  const read = existsSync("fixed")
    ? await pool.query<{ id: string }>(`SELECT id, name, email FROM ${table} WHERE email = $1`, [email])
    : await pool.query<{ id: string }>(`SELECT id, name, email FROM ${table} WHERE id = $1`, [id + 1]);
  return read.rows[0];
}
// Two routes that fail in two places, so each failure has its own capture.
app.post("/signup/unique", async (req, res) => {
  const found = await signup("signup_unique", req.body);
  if (!found) throw new Error("the new customer was not found");
  res.json({ id: found.id });
});
app.post("/signup/plain", async (req, res) => {
  const found = await signup("signup_plain", req.body);
  if (!found) throw new TypeError("the new customer was not found");
  res.json({ id: found.id });
});
app.listen(Number(process.env.PORT ?? "0"), "127.0.0.1");
