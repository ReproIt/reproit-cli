// Trial 20 with mysql2 (decision 240). GET /customers/by-email/:email reads
// one customer through a pool, and a lock on the table makes the query wait.
// The fix is a file named `fixed` in the working directory: it gives the
// query mysql2's own `timeout` of 1 s, and a busy answer.
import "../../src/register.ts";
import * as reproit from "../../src/index.ts";
import express from "express";
import mysql from "mysql2/promise.js";
import { existsSync } from "node:fs";

const SQL = "SELECT id FROM customers WHERE email = ?";
const pool = mysql.createPool({ uri: process.env.MYSQL_URL ?? "", connectionLimit: 2 });

const app = express();
app.use(reproit.express());
app.get("/ready", (_req, res) => {
  res.send("ready");
});
app.get("/customers/by-email/:email", async (req, res) => {
  const options = existsSync("fixed") ? { sql: SQL, timeout: 1_000 } : { sql: SQL };
  try {
    const [rows] = await pool.query<mysql.RowDataPacket[]>(options, [req.params.email]);
    if (rows[0]) res.send(String(rows[0].id));
    else res.status(404).send("no such customer");
  } catch {
    res.status(423).send("busy, try again");
  }
});
app.listen(Number(process.env.PORT ?? "0"), "127.0.0.1");
