// The round trip of a MySQL bug under Fastify. mysql2 gives a DECIMAL column
// as a string, so `price.toFixed` throws and the order fails with a 500. The
// fix is a file named `fixed` in the working directory, so replay of the same
// source runs the new code. A file named `fixed-sql` changes the query and
// fixes the code, which only seeded replay can prove (decision 227).
import "../../src/register.ts";
import * as reproit from "../../src/index.ts";
import Fastify from "fastify";
import mysql from "mysql2/promise.js";
import { existsSync } from "node:fs";

const pool = mysql.createPool({ uri: process.env.MYSQL_URL ?? "", connectionLimit: 2 });
await pool.query("CREATE TABLE IF NOT EXISTS products (sku varchar(20) PRIMARY KEY, price decimal(10,2) NOT NULL)");
await pool.query("INSERT IGNORE INTO products VALUES ('MUG-1', 12.50)");

const app = Fastify();
await app.register(reproit.fastify);
app.get("/ready", () => ({ ok: true }));
app.get("/orders/:sku", async (request, reply) => {
  const { sku } = request.params as { sku: string };
  const sql = existsSync("fixed-sql")
    ? "SELECT sku, price FROM products WHERE sku = ?"
    : "SELECT price FROM products WHERE sku = ?";
  const [rows] = await pool.execute<mysql.RowDataPacket[]>(sql, [sku]);
  const price = rows[0]?.price as number | undefined;
  if (price === undefined) return reply.status(404).send({ error: "no such product" });
  const fixed = existsSync("fixed") || existsSync("fixed-sql");
  const total = fixed ? Number(price) * 2 : price.toFixed(2);
  return { sku, total };
});
await app.listen({ port: Number(process.env.PORT ?? "0"), host: "127.0.0.1" });
