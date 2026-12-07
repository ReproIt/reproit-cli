// The shape of adoption trial 22 (decision 254), with pg when DATABASE_URL
// is set and with mysql2 when MYSQL_URL is set. `name` next to `email` is a
// person field, so `{"name": "log-bug"}` replays with a mask. Then the app
// does not take its early return: it writes to the database and calls the
// webhook, which the capture holds only for an earlier request. The webhook
// URL is in the file `hook-url`, so replay calls the same URL. A file named
// `fixed-sql` fixes the query bug of GET /customers/by-email/:email, which
// only seeded replay can prove. A file named `fixed-code` fixes the code bug
// of GET /customers/latest, with the same query.
import "../../src/register.ts";
import * as reproit from "../../src/index.ts";
import express from "express";
import mysql from "mysql2/promise.js";
import { existsSync, readFileSync } from "node:fs";
import pg from "pg";

interface Customer {
  name: string;
  email: string;
  address: string;
}

const hook = readFileSync("hook-url", "utf8").trim();
const mysqlUrl = process.env.MYSQL_URL;
const pgPool = mysqlUrl ? undefined : new pg.Pool({ connectionString: process.env.DATABASE_URL, max: 2 });
const mysqlPool = mysqlUrl ? mysql.createPool({ uri: mysqlUrl, connectionLimit: 2 }) : undefined;

/** Runs `sql` with `$n` placeholders, as `?` placeholders on MySQL. */
async function query(sql: string, params: string[] = []): Promise<Customer[]> {
  if (pgPool) return (await pgPool.query<Customer>(sql, params)).rows;
  const [rows] = await mysqlPool!.execute<mysql.RowDataPacket[]>(sql.replace(/\$\d+/g, "?"), params);
  return rows as Customer[];
}

// Seeded replay knows the row of a pg INSERT only from the rows it returns.
// Without them a later read by the email of the row is `incomplete`.
const returning = pgPool ? " RETURNING id" : "";
const id = mysqlUrl ? "BIGINT PRIMARY KEY AUTO_INCREMENT" : "BIGSERIAL PRIMARY KEY";
await query(`CREATE TABLE IF NOT EXISTS customers (id ${id}, name VARCHAR(160),
  email VARCHAR(255) UNIQUE, address VARCHAR(512))`);

const app = express();
app.use(reproit.express());
app.use(express.json());
app.get("/ready", (_req, res) => {
  res.send("ready");
});
app.post("/customers", async (req, res) => {
  const customer = req.body as Customer;
  if (customer.name === "log-bug") {
    console.error("notification dispatch failed, returning success anyway");
    res.json({ ok: true });
    return;
  }
  await query(`INSERT INTO customers (name, email, address) VALUES ($1, $2, $3)${returning}`, [customer.name, customer.email, customer.address]);
  await fetch(hook);
  res.json({ ok: true });
});
// Only a webhook call, so its operation diverges at an HTTP call and replay
// stays strict.
app.post("/pings", async (req, res) => {
  if ((req.body as Customer).name === "log-bug") {
    console.error("ping dropped");
    res.json({ ok: true });
    return;
  }
  await fetch(hook);
  res.json({ pinged: true });
});
// The query bug of trial 22: the email is looked up in `address`.
app.get("/customers/by-email/:email", async (req, res) => {
  const column = existsSync("fixed-sql") ? "email" : "address";
  const [customer] = await query(`SELECT name, email, address FROM customers WHERE ${column} = $1 LIMIT 1`, [req.params.email]);
  if (!customer) throw new Error("customer query returned no row");
  res.json(customer);
});
// A code bug with the same query before and after the fix.
app.get("/customers/latest", async (_req, res) => {
  const [customer] = await query("SELECT name, email, address FROM customers ORDER BY id DESC LIMIT 1");
  if (!customer) {
    res.status(404).send("no customer");
    return;
  }
  if (!existsSync("fixed-code")) throw new Error("latest customer has no phone");
  res.json({ email: customer.email });
});
app.listen(Number(process.env.PORT ?? "0"), "127.0.0.1");
