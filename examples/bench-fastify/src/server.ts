// The Node.js record-cost benchmark app (examples/bench.sh bench-fastify):
// one checkout route with a Postgres read, two Redis calls, and two
// outbound HTTP calls, as a typical backend request has. The load script
// (load.mjs) serves the outbound calls, so their CPU is not the app's.
// The saturation gate loads `/orders` instead: a write with one Postgres
// update and one Redis call and no outbound call, as in the Node.js trials,
// where record mode cut peak throughput by 31% to 40% (decision 326).
import "@reproit/sdk/register";
import * as reproit from "@reproit/sdk";
import path from "node:path";
import Fastify from "fastify";
import { Redis } from "ioredis";
import pg from "pg";

function envVar(name: string): string {
  const value = process.env[name];
  if (!value) throw new Error(`${name} is not set`);
  return value;
}

const db = new pg.Pool({ connectionString: envVar("DATABASE_URL"), max: 8 });
// No wait for the WAL flush at commit, so the writes of /orders do not make
// Postgres the bottleneck: the gate measures the app (decision 326).
db.on("connect", (client) => {
  client.query("SET synchronous_commit TO off").catch(() => undefined);
});
const cache = new Redis(envVar("REDIS_URL"));
const payments = envVar("PAYMENTS_URL");
await db.query(
  "CREATE TABLE IF NOT EXISTS bench_items (id INT PRIMARY KEY, name TEXT NOT NULL, price NUMERIC(12,2) NOT NULL)",
);
await db.query(
  "INSERT INTO bench_items VALUES (1, 'lamp', 49.90), (2, 'desk', 210.00) ON CONFLICT (id) DO NOTHING",
);

// Many rows, so concurrent writes do not wait for one row lock and the app,
// not Postgres, is the bottleneck.
await db.query("CREATE TABLE IF NOT EXISTS bench_stock (id INT PRIMARY KEY, stock BIGINT NOT NULL)");
await db.query(
  "INSERT INTO bench_stock SELECT n, 1000000000 FROM generate_series(1, 1000) n ON CONFLICT (id) DO NOTHING",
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
app.post("/orders", async (request, reply) => {
  const { item } = request.body as { item: number };
  const result = await db.query("UPDATE bench_stock SET stock = stock - 1 WHERE id = $1 RETURNING stock", [item]);
  if (result.rowCount === 0) return reply.code(404).send({ error: "no such item" });
  await cache.del("bench:summary");
  return reply.code(201).send({ item, stock: Number(result.rows[0].stock) });
});

// The planted bug of the cross-OS replay matrix (examples/matrix.mjs). A
// price reads the item from Postgres and its discount from Redis. An item
// with no cached discount gives null, and the route reads a field of it, so
// the request fails with a 500. Fix: use 0 when the discount is null.
app.get("/price/:item", async (request, reply) => {
  const item = Number((request.params as { item: string }).item);
  const { rows } = await db.query("SELECT id, name, price FROM bench_items WHERE id = $1", [item]);
  if (rows.length === 0) return reply.code(404).send({ error: "no such item" });
  const cached = await cache.get(`bench:discount:${item}`);
  const discount = (JSON.parse(cached ?? "null") as { percent: number }).percent; // BUG
  return { item, price: Number(rows[0].price) * (1 - discount / 100) };
});

// The OS bug of the cross-OS matrix: the path separator of a client system.
// Only a client of the server's own system takes the native branch, which has
// the bug, so a capture fails only on the system that served it.
const SEPARATORS: Record<string, string> = { linux: "/", macos: "/", windows: "\\" };
const NATIVE = ({ linux: "linux", darwin: "macos", win32: "windows" } as Record<string, string>)[
  process.platform
];
app.get("/separator/:system", async (request, reply) => {
  const { system } = request.params as { system: string };
  if (!Object.hasOwn(SEPARATORS, system)) return reply.code(404).send({ error: "no such system" });
  // OS BUG: the native separator is the first character, not the second.
  const separator = system === NATIVE ? path.sep[1].slice(0) : SEPARATORS[system];
  return { system, separator };
});
await app.listen({ port: Number(process.env.PORT ?? "8080"), host: "127.0.0.1" });
