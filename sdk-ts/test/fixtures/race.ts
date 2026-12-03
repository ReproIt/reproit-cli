// A check-then-decrement race, as in the adoption trial 9 app. Concurrent
// orders read the stock, then each decrements it, so the stock goes
// negative. An assertion makes that a failure.
import "../../src/register.ts";
import * as reproit from "../../src/index.ts";
import express from "express";
import pg from "pg";
import { createClient } from "redis";

const pool = new pg.Pool({ connectionString: process.env.DATABASE_URL, max: 10 });
await pool.query(`CREATE TABLE IF NOT EXISTS race_items (id int PRIMARY KEY, name text NOT NULL, stock int NOT NULL);
  CREATE TABLE IF NOT EXISTS race_orders (id serial PRIMARY KEY, item_id int NOT NULL, qty int NOT NULL)`);
await pool.query("INSERT INTO race_items VALUES (1, 'lamp', 3) ON CONFLICT DO NOTHING");

const cache = createClient({ url: process.env.REDIS_URL });
await cache.connect();

interface Item {
  id: number;
  name: string;
  stock: number;
}

async function item(id: number): Promise<Item | undefined> {
  const key = `item:${id}`;
  const hit = await cache.get(key);
  if (hit) return JSON.parse(hit) as Item;
  const { rows } = await pool.query<Item>("SELECT * FROM race_items WHERE id = $1", [id]);
  if (rows[0]) await cache.set(key, JSON.stringify(rows[0]), { EX: 60 });
  return rows[0];
}

const app = express();
app.use(reproit.express());
app.use(express.json());
app.post("/orders", async (req, res) => {
  const { id, qty } = req.body as { id: number; qty: number };
  if (!(await item(id))) return res.status(404).json({ error: "not found" });
  const { rows: [fresh] } = await pool.query<{ stock: number }>("SELECT stock FROM race_items WHERE id = $1", [id]);
  if (!fresh || fresh.stock < qty) return res.status(409).json({ error: "out of stock" });
  const sql = "UPDATE race_items SET stock = stock - $1 WHERE id = $2 RETURNING stock";
  const { rows: [after] } = await pool.query<{ stock: number }>(sql, [qty, id]);
  if (!after) return res.status(409).json({ error: "out of stock" });
  if (after.stock < 0) reproit.fail("stock went negative");
  const insert = "INSERT INTO race_orders (item_id, qty) VALUES ($1, $2) RETURNING id";
  const { rows: [order] } = await pool.query<{ id: number }>(insert, [id, qty]);
  res.status(201).json({ order: order?.id, left: after.stock });
});
app.listen(Number(process.env.PORT ?? "0"), "127.0.0.1");
