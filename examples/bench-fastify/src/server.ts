// The Node.js record-cost benchmark app (examples/bench.sh bench-fastify):
// one checkout route with a Postgres read, two Redis calls, and two
// outbound HTTP calls, as a typical backend request has. The load script
// (load.mjs) serves the outbound calls, so their CPU is not the app's.
import "@reproit/sdk/register";
import * as reproit from "@reproit/sdk";
import Fastify from "fastify";
import { Redis } from "ioredis";
import pg from "pg";

function envVar(name: string): string {
  const value = process.env[name];
  if (!value) throw new Error(`${name} is not set`);
  return value;
}

const db = new pg.Pool({ connectionString: envVar("DATABASE_URL"), max: 8 });
const cache = new Redis(envVar("REDIS_URL"));
const payments = envVar("PAYMENTS_URL");
await db.query(
  "CREATE TABLE IF NOT EXISTS bench_items (id INT PRIMARY KEY, name TEXT NOT NULL, price NUMERIC(12,2) NOT NULL)",
);
await db.query(
  "INSERT INTO bench_items VALUES (1, 'lamp', 49.90), (2, 'desk', 210.00) ON CONFLICT (id) DO NOTHING",
);

type Checkout = { item: number; quantity: number; key: string; email: string };

const app = Fastify();
await app.register(reproit.fastify);
app.get("/health", () => ({ ok: true }));
app.post("/checkout", async (request, reply) => {
  const order = request.body as Checkout;
  const { rows } = await db.query("SELECT id, name, price FROM bench_items WHERE id = $1", [order.item]);
  if (rows.length === 0) return reply.code(404).send({ error: "no such item" });
  const total = Number(rows[0].price) * order.quantity;
  const orders = await cache.incr("bench:orders");
  await cache.set(`bench:last:${order.email}`, String(total), "EX", 60);
  const status = await fetch(`${payments}/status/${encodeURIComponent(order.key)}`);
  const paid = (await status.json()) as { paid: boolean };
  if (paid.paid) return { total, orders, charge: null };
  const charge = await fetch(`${payments}/charge`, {
    method: "POST",
    // An opaque key, as payment APIs issue them. A key with a secret word
    // in it ("token") makes each record that holds it parse (decision 209).
    headers: { "content-type": "application/json", authorization: "Bearer sk_bench_7f3a9c2e5b1d4a68" },
    body: JSON.stringify({ key: order.key, amount: total }),
  });
  return { total, orders, charge: await charge.json() };
});
await app.listen({ port: Number(process.env.PORT ?? "8080"), host: "127.0.0.1" });
