// The shape of adoption trial 20 (Express and pg). GET
// /customers/by-email/:email reads one customer by the email in the path.
// The bug: a lock on the table makes the query wait with no limit, until the
// process is killed. The fix gives the query a client timeout of 1 s with
// pg's `query_timeout`, and a busy answer. The fix is a file named `fixed`
// in the working directory, so replay of the same source runs the new code.
// The /pooled routes share a pool of one client: while GET
// /pooled/by-email/:email holds it on the locked table, GET /pooled/count
// waits for the pool. As pino-http does, a log line ends each response after
// the SDK ended its operation, and reads the clock then (trial 21).
import "../../src/register.ts";
import * as reproit from "../../src/index.ts";
import express from "express";
import { existsSync } from "node:fs";
import pg from "pg";
import pino from "pino";

const SQL = "SELECT id FROM customers WHERE email = $1";
const pool = new pg.Pool({ connectionString: process.env.DATABASE_URL, max: 2 });
const small = new pg.Pool({ connectionString: process.env.DATABASE_URL, max: 1 });

const log = pino();
const app = express();
app.use(reproit.express());
app.use((_req, res, next) => {
  res.on("finish", () => log.info({ status: res.statusCode }, "request completed"));
  next();
});
app.get("/ready", (_req, res) => {
  res.send("ready");
});
app.get("/customers/by-email/:email", async (req, res) => {
  const config = existsSync("fixed")
    ? { text: SQL, values: [req.params.email], query_timeout: 1_000 }
    : { text: SQL, values: [req.params.email] };
  try {
    const { rows } = await pool.query<{ id: string }>(config);
    if (rows[0]) res.send(rows[0].id);
    else res.status(404).send("no such customer");
  } catch {
    res.status(423).send("busy, try again");
  }
});
app.get("/pooled/by-email/:email", async (req, res) => {
  const { rows } = await small.query<{ id: string }>(SQL, [req.params.email]);
  res.send(rows[0]?.id ?? "none");
});
app.get("/pooled/count", async (_req, res) => {
  const { rows } = await small.query<{ count: string }>("SELECT count(*) FROM customers");
  res.send(rows[0]?.count ?? "none");
});
log.info("starting");
app.listen(Number(process.env.PORT ?? "0"), "127.0.0.1");
