// The shape of adoption trial 11: a pg row with a `name` column is cached in
// Redis as JSON text, and a later request reads it back from the cache and
// fails. The name has three characters, so only a field rule can mask it in
// the cached text. The fix is a file named `fixed` in the working directory,
// so replay of the same source runs the new code.
import "../../src/register.ts";
import * as reproit from "../../src/index.ts";
import express from "express";
import { existsSync } from "node:fs";
import pg from "pg";
import { createClient } from "redis";

const pool = new pg.Pool({ connectionString: process.env.DATABASE_URL, max: 2 });
await pool.query(`CREATE TABLE IF NOT EXISTS mugs (id int PRIMARY KEY, name text NOT NULL, price_cents int NOT NULL, stock int)`);
// A column list names the parameters, so the rule masks the name here too.
const insert = "INSERT INTO mugs (id, name, price_cents, stock) VALUES ($1, $2, $3, NULL) ON CONFLICT DO NOTHING";
await pool.query(insert, [1, "Mug", 1200]);

const cache = createClient({ url: process.env.REDIS_URL });
await cache.connect();

interface Mug {
  id: number;
  name: string;
  price_cents: number;
  stock: number | null;
}

async function mug(id: number): Promise<Mug | undefined> {
  const key = `mug:${id}`;
  const hit = await cache.get(key);
  if (hit) return JSON.parse(hit) as Mug;
  const { rows } = await pool.query<Mug>("SELECT id, name, price_cents, stock FROM mugs WHERE id = $1", [id]);
  if (rows[0]) await cache.set(key, JSON.stringify(rows[0]), { EX: 60 });
  return rows[0];
}

const app = express();
app.use(reproit.express());
app.get("/mugs/:id", async (req, res) => {
  const found = await mug(Number(req.params.id));
  if (!found) return res.status(404).json({ error: "not found" });
  res.json(found);
});
// The bug: a mug with no stock count fails the label.
app.get("/mugs/:id/label", async (req, res) => {
  const found = await mug(Number(req.params.id));
  if (!found) return res.status(404).json({ error: "not found" });
  const stock = existsSync("fixed") ? (found.stock ?? 0) : (found.stock as number);
  res.json({ label: `${found.name}: ${(found.price_cents / 100).toFixed(2)}, ${stock.toFixed(0)} left` });
});
app.listen(Number(process.env.PORT ?? "0"), "127.0.0.1");
