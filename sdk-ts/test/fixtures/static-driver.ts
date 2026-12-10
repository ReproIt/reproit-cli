// The app of late-driver.ts with pg in a static import next to the SDK's.
// Node.js resolves every static import before the SDK runs, so the SDK must
// hook pg when pg loads, not when "pg" resolves.
import "../../src/register.ts";
import * as reproit from "../../src/index.ts";
import express from "express";
import pg from "pg";

const app = express();
app.use(reproit.express());
app.get("/answer", async (_req, res) => {
  const client = new pg.Client({ connectionString: process.env.DATABASE_URL });
  await client.connect();
  const { rows } = await client.query<{ answer: number }>("SELECT 41 + 1 AS answer");
  await client.end();
  res.status(500).json({ error: `the answer ${rows[0]?.answer} is not accepted` });
});
app.listen(Number(process.env.PORT ?? "0"), "127.0.0.1");
