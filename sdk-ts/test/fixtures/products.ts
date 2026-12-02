// An app that caches `JSON.stringify(row)` of a pg row in Redis, as the
// adoption trial's app did. The columns are not in alphabetical order, so
// the cached text depends on the column order of the row object.
import "../../src/register.ts";
import * as reproit from "../../src/index.ts";
import express from "express";
import pg from "pg";
import { createClient } from "redis";

const pool = new pg.Pool({ connectionString: process.env.DATABASE_URL, max: 2 });
await pool.query(`CREATE TABLE IF NOT EXISTS products (id int PRIMARY KEY, name text NOT NULL, price int, category text NOT NULL)`);
await pool.query(`INSERT INTO products VALUES (1, 'lamp', 1200, 'home'), (2, 'mystery', NULL, 'toys') ON CONFLICT DO NOTHING`);

const cache = createClient({ url: process.env.REDIS_URL });
await cache.connect();

interface Product {
  id: number;
  name: string;
  price: number | null;
  category: string;
}

const app = express();
app.use(reproit.express());
app.get("/products/:id", async (req, res) => {
  const key = `product:${req.params.id}`;
  const cached = await cache.get(key);
  if (cached) return res.json(JSON.parse(cached));
  const sql = "SELECT id, name, price, category FROM products WHERE id = $1";
  const { rows } = await pool.query<Product>(sql, [Number(req.params.id)]);
  const product = rows[0];
  if (!product) return res.status(404).json({ error: "not found" });
  await cache.set(key, JSON.stringify(product), { EX: 30 });
  // A product with no price is the bug: the route fails after the cache write.
  res.json({ ...product, label: `${product.name} ${(product.price as number).toFixed(0)}` });
});
app.listen(Number(process.env.PORT ?? "0"), "127.0.0.1");
