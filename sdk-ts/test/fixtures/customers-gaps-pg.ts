// The shape of adoption trial 34 (decision 304), with pg. GET /customers/new
// inserts a customer and reads it by its new ID. GET /customers/:id finds a
// customer or gives 404. The planted bugs: the legacy lookup takes the first
// customer for any ID, and the search compares the name with the email.
// `fixed-legacy` and `fixed-search` in the working directory fix them.
import "../../src/register.ts";
import * as reproit from "../../src/index.ts";
import express from "express";
import { existsSync } from "node:fs";
import pg from "pg";

const pool = new pg.Pool({ connectionString: process.env.DATABASE_URL, max: 2 });
await pool.query("CREATE TABLE IF NOT EXISTS gap_customers (id bigserial PRIMARY KEY, name varchar(200), email varchar(254), address varchar(500))");
await pool.query("INSERT INTO gap_customers (name, email, address) SELECT 'Ann Lee', 'ann@example.com', '1 Main St' WHERE NOT EXISTS (SELECT 1 FROM gap_customers)");
const CUSTOMER = "SELECT id, name, email, address FROM gap_customers";

const app = express();
app.use(reproit.express());
app.get("/ready", (_req, res) => {
  res.send("ready");
});
app.get("/customers/new", async (req, res) => {
  const email = typeof req.query.email === "string" ? req.query.email : "";
  const made = await pool.query<{ id: string }>("INSERT INTO gap_customers (name, email, address) VALUES ($1, $2, $3) RETURNING id", ["New", email, "3 New St"]);
  const read = await pool.query(`${CUSTOMER} WHERE id = $1`, [made.rows[0]?.id]);
  res.json(read.rows[0]);
});
async function search(req: express.Request, res: express.Response, failure: ErrorConstructor): Promise<void> {
  const fixed = existsSync("fixed-search");
  const read = await pool.query(`${CUSTOMER} WHERE ${fixed ? "email" : "name"} = $1`, [String(req.params.email)]);
  if (read.rows[0]) {
    res.json(read.rows[0]);
  } else if (fixed) {
    res.status(404).send("customer not found");
  } else {
    throw new failure("the search found no customer");
  }
}
// Each failure has its own route and error type, so each has its own capture.
app.get("/customers/search/:email", (req, res) => search(req, res, RangeError));
app.get("/customers/find/:email", (req, res) => search(req, res, TypeError));
app.get("/customers/:id", async (req, res) => {
  const read = await pool.query(`${CUSTOMER} WHERE id = $1`, [req.params.id]);
  if (read.rows[0]) res.json(read.rows[0]);
  else res.status(404).send("customer not found");
});
app.get("/legacy/customers/:id", async (req, res) => {
  if (existsSync("fixed-legacy")) {
    const read = await pool.query(`${CUSTOMER} WHERE id = $1`, [req.params.id]);
    if (read.rows[0]) res.json(read.rows[0]);
    else res.status(404).send("customer not found");
    return;
  }
  const first = await pool.query<{ id: string }>(`${CUSTOMER} LIMIT 1`);
  if (String(first.rows[0]?.id) !== req.params.id) throw new Error("the fallback record");
  res.json(first.rows[0]);
});
app.listen(Number(process.env.PORT ?? "0"), "127.0.0.1");
