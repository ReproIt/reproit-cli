// The shape of adoption trial 42 (decision 314), with pg. The summary counts
// the active customers with an ID. The planted bug counts the inactive ones,
// so an active customer gets 0, and the route fails. The capture holds only
// the count, never the customer row. `fixed-summary` in the working
// directory fixes the query.
import "../../src/register.ts";
import * as reproit from "../../src/index.ts";
import express from "express";
import { existsSync } from "node:fs";
import pg from "pg";

const pool = new pg.Pool({ connectionString: process.env.DATABASE_URL, max: 2 });
await pool.query("CREATE TABLE IF NOT EXISTS summary_customers (id bigserial PRIMARY KEY, name text NOT NULL, active boolean NOT NULL)");
await pool.query("INSERT INTO summary_customers (name, active) SELECT 'Ann', true WHERE NOT EXISTS (SELECT 1 FROM summary_customers)");

const app = express();
app.use(reproit.express());
app.get("/ready", (_req, res) => {
  res.send("ready");
});
app.get("/customers/:id/summary", async (req, res) => {
  const active = existsSync("fixed-summary") ? "true" : "false";
  const sql = `SELECT count(*)::int AS customer_count FROM summary_customers WHERE id=$1 AND active=${active}`;
  const read = await pool.query<{ customer_count: number }>(sql, [req.params.id]);
  const count = read.rows[0]?.customer_count ?? 0;
  if (count !== 1) throw new Error("the summary found no active customer");
  res.json({ id: req.params.id, customer_count: count });
});
app.listen(Number(process.env.PORT ?? "0"), "127.0.0.1");
