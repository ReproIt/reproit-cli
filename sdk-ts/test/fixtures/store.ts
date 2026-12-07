// An app with Postgres (pg), node-redis, and ioredis, for the seeded replay
// test. Startup runs its migration, so seeded replay runs it live too.
import "../../src/register.ts";
import * as reproit from "../../src/index.ts";
import express from "express";
import { Redis } from "ioredis";
import pg from "pg";
import { createClient, createClientPool } from "redis";

const pool = new pg.Pool({ connectionString: process.env.DATABASE_URL, max: 2 });
await pool.query(`CREATE TABLE IF NOT EXISTS todos (id int PRIMARY KEY, title text NOT NULL, done bool NOT NULL)`);
await pool.query(`CREATE SCHEMA IF NOT EXISTS audit`);
await pool.query(`CREATE TABLE IF NOT EXISTS audit.notes (id int PRIMARY KEY, todo_id int NOT NULL, note text NOT NULL)`);
await pool.query(`INSERT INTO todos VALUES (1, 'write', false), (2, 'test', true) ON CONFLICT DO NOTHING`);
await pool.query(`INSERT INTO audit.notes VALUES (10, 1, 'first') ON CONFLICT DO NOTHING`);

const nodeRedis = createClient({ url: process.env.REDIS_URL });
await nodeRedis.connect();
const ioredis = new Redis(process.env.REDIS_URL ?? "");
// A pool of one makes a client for a second command at the same time.
const redisPool = createClientPool({ url: process.env.REDIS_URL }, { minimum: 1, maximum: 2 });
await redisPool.connect();

const app = express();
app.use(reproit.express());
app.get("/todo/:id", async (req, res) => {
  const sql = "SELECT id, title, done FROM todos WHERE id = $1";
  const { rows } = await pool.query<{ id: number; title: string; done: boolean }>(sql, [Number(req.params.id)]);
  await nodeRedis.set(`seen:${req.params.id}`, "node-redis");
  const cached = await ioredis.get(`seen:${req.params.id}`);
  res.json({ todo: rows[0] ?? null, cached });
});
app.get("/pool", async (_req, res) => {
  res.json(await Promise.all([redisPool.get("seen:1"), redisPool.get("seen:2")]));
});
app.get("/count", async (_req, res) => {
  const { rows } = await pool.query("SELECT count(*) AS n, max(id) + 1 AS next FROM todos");
  res.json(rows[0]);
});
app.get("/join", async (_req, res) => {
  const { rows } = await pool.query("SELECT t.title, n.note FROM todos t JOIN audit.notes n ON n.todo_id = t.id");
  res.json(rows);
});
// Prisma's pg adapter asks for rows as arrays.
app.get("/array", async (_req, res) => {
  const { rows } = await pool.query({ text: "SELECT id, title FROM todos ORDER BY id", rowMode: "array" });
  res.json(rows);
});
app.listen(Number(process.env.PORT ?? "0"), "127.0.0.1");
