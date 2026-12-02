// The app of drift.test.ts. Its `pg` is a fake in the test project, so the
// test can change the library's shape. `pg.method` names the query method of
// that version.
import "../../src/register.ts";
import * as reproit from "../../src/index.ts";
import express from "express";
import pg from "pg";

type Query = (sql: string) => Promise<{ rows: unknown[] }>;
const { Client, method } = pg as unknown as { Client: new () => Record<string, Query>; method: string };
const client = new Client();
const query: Query = (sql) => (client[method] as Query).call(client, sql);

const app = express();
app.use(reproit.express());
app.get("/items", async (_req, res) => {
  res.json((await query("SELECT id FROM items")).rows);
});
app.get("/fail", async (_req, res) => {
  const { rows } = await query("SELECT id FROM items WHERE id = 0");
  res.status(500).json({ found: rows.length });
});
app.get("/quit", (_req, res) => {
  res.on("finish", () => setTimeout(() => process.exit(0), 500));
  res.json({ ok: true });
});
app.listen(Number(process.env.PORT), "127.0.0.1");
