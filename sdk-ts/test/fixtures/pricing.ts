// The shape of adoption trial 12 (Fastify and pg). An order reads the price
// by the primary key `sku` and does not select the key. The bug: the order
// INSERT has no tax, and `tax_cents` is NOT NULL, so the order fails. The
// fix asks a tax service for the rate (a new outbound call) and adds the tax
// to the INSERT. The fix is a file named `fixed` in the working directory,
// so replay of the same source runs the new code.
import "../../src/register.ts";
import * as reproit from "../../src/index.ts";
import Fastify from "fastify";
import { existsSync } from "node:fs";
import pg from "pg";

const pool = new pg.Pool({ connectionString: process.env.DATABASE_URL, max: 2 });
await pool.query("CREATE TABLE IF NOT EXISTS catalog (sku text PRIMARY KEY, name text NOT NULL, price_cents int NOT NULL)");
await pool.query(`CREATE TABLE IF NOT EXISTS catalog_orders (id serial PRIMARY KEY, sku text NOT NULL,
  total_cents int NOT NULL, tax_cents int NOT NULL)`);

const app = Fastify();
await app.register(reproit.fastify);
app.get("/ready", () => ({ ok: true }));
app.post("/orders", async (request, reply) => {
  const { sku, qty } = request.body as { sku: string; qty: number };
  const { rows } = await pool.query<{ price_cents: number }>("SELECT price_cents FROM catalog WHERE sku = $1", [sku]);
  const price = rows[0]?.price_cents;
  if (price === undefined) return reply.status(404).send({ error: "no such product" });
  const total = price * qty;
  if (existsSync("fixed")) {
    const rate = (await (await fetch(`http://tax.test/rate?sku=${sku}`)).json()) as { basis_points: number };
    const tax = Math.round((total * rate.basis_points) / 10_000);
    await pool.query("INSERT INTO catalog_orders (sku, total_cents, tax_cents) VALUES ($1, $2, $3)", [sku, total, tax]);
    return reply.status(201).send({ total_cents: total, tax_cents: tax });
  }
  await pool.query("INSERT INTO catalog_orders (sku, total_cents) VALUES ($1, $2)", [sku, total]);
  return reply.status(201).send({ total_cents: total });
});
await app.listen({ port: Number(process.env.PORT ?? "0"), host: "127.0.0.1" });
