// The app of the typed date test in redaction.test.ts. `/event` reads a row
// whose time in milliseconds passes the Luhn check, and answers with the
// time as ISO text and as a plain number (decision 249). `/quit` exits with
// code 0 a moment later.
import "../../src/register.ts";
import * as reproit from "../../src/index.ts";
import express from "express";
import pg from "pg";

const pool = new pg.Pool({ connectionString: process.env.DATABASE_URL });
const app = express();
app.use(reproit.express());
app.get("/event", async (_req, res) => {
  const { rows } = await pool.query("SELECT id, at FROM events WHERE id = 1");
  const at = (rows[0] as { at: Date }).at;
  res.json({ at: at.toISOString(), ms: at.getTime() });
});
app.get("/quit", (_req, res) => {
  res.on("finish", () => setTimeout(() => process.exit(0), 500));
  res.json({ ok: true });
});
app.listen(Number(process.env.PORT), "127.0.0.1");
