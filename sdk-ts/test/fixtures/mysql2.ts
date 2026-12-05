// Every API shape of the mysql2 hook under Express: the callback API and
// `mysql2/promise`, `query` and `execute`, on connections and pools, reads,
// writes, several statements, and errors. Each route answers with what the
// app saw, so replay gives `same` only when the hook rebuilds the library's
// own shapes. `MYSQL_URL` names the server.
import "../../src/register.ts";
import * as reproit from "../../src/index.ts";
import express from "express";
import mysql from "mysql2";
import mysqlPromise from "mysql2/promise.js";
import { createHash } from "node:crypto";
import { inspect } from "node:util";

const url = process.env.MYSQL_URL ?? "";
const connection = mysql.createConnection(url);
const pool = mysql.createPool({ uri: url, connectionLimit: 2, multipleStatements: true });
const promisePool = mysqlPromise.createPool({ uri: url, connectionLimit: 2 });
const promiseConnection = await mysqlPromise.createConnection(url);
// In replay the handshake and a ping end at once, with no server.
await new Promise<void>((resolve, reject) => connection.connect((error) => (error ? reject(error) : resolve())));
await promiseConnection.query(`CREATE TABLE IF NOT EXISTS items (id int PRIMARY KEY, name varchar(50) NOT NULL,
  price decimal(10,2), added datetime, data blob, doc json, note varchar(50))`);
await promiseConnection.query(`CREATE TABLE IF NOT EXISTS accounts (id int AUTO_INCREMENT PRIMARY KEY,
  email varchar(100) NOT NULL, password_hash varchar(100) NOT NULL)`);
await promiseConnection.query("DELETE FROM items");
await promiseConnection.execute("INSERT INTO items VALUES (?, ?, ?, ?, ?, ?, ?), (?, ?, ?, ?, ?, ?, ?)", [
  1, "lamp", "12.50", new Date(Date.UTC(2026, 0, 2, 3, 4, 5)), Buffer.from("bytes"), JSON.stringify({ b: 1, a: [2] }), null,
  2, "mug", null, null, null, null, "second",
]);

type Done = (error: Error | null, rows?: unknown, fields?: unknown) => void;

/** What the app saw: the result, its JSON, its printed form, and the
 * columns. */
function seen(rows: unknown, fields: unknown): Record<string, unknown> {
  const columns = Array.isArray(fields) ? fields.flat().map((f: mysql.FieldPacket | undefined) => f && [f.name, f.type, f.table, f.db]) : null;
  return { json: JSON.stringify(rows), printed: inspect(rows, { depth: 4 }), columns, hasFields: fields !== undefined };
}

function failed(error: unknown): Record<string, unknown> {
  const e = error as Error & Record<string, unknown>;
  return { type: e.constructor.name, keys: Object.keys(e), message: e.message, code: e.code, errno: e.errno, sqlState: e.sqlState, sql: e.sql, fatal: e.fatal };
}

/** The callback API as a promise of what the app saw. */
function viaCallback(call: (done: Done) => void): Promise<Record<string, unknown>> {
  return new Promise((resolve) => call((error, rows, fields) => resolve(error ? failed(error) : seen(rows, fields))));
}

const app = express();
app.use(reproit.express());
app.use(express.json());
const select = "SELECT id, name, price, added, data, doc, note FROM items WHERE id <= ? ORDER BY id";
app.get("/promise/query", async (_req, res) => {
  const [rows, fields] = await promisePool.query(select, [2]);
  res.json(seen(rows, fields));
});
app.get("/promise/execute", async (_req, res) => {
  const [rows, fields] = await promiseConnection.execute(select, [2]);
  res.json(seen(rows, fields));
});
app.get("/callback/query", async (_req, res) => {
  res.json(await viaCallback((done) => connection.query({ sql: select, rowsAsArray: true }, [1], done)));
});
app.get("/callback/execute", async (_req, res) => {
  res.json(await viaCallback((done) => pool.execute(select, [2], done)));
});
app.get("/callback/pool-connection", async (_req, res) => {
  const result = await new Promise((resolve, reject) => {
    pool.getConnection((error, conn) => {
      if (error) return reject(error);
      conn.query("SELECT name FROM items WHERE id = ?", [1], (failure, rows, fields) => {
        conn.release();
        resolve(failure ? failed(failure) : seen(rows, fields));
      });
    });
  });
  res.json(result);
});
app.get("/promise/pool-connection", async (_req, res) => {
  const conn = await promisePool.getConnection();
  try {
    await conn.ping();
    const [rows, fields] = await conn.query("SELECT name FROM items WHERE id = ?", [2]);
    res.json(seen(rows, fields));
  } finally {
    conn.release();
  }
});
app.get("/write", async (_req, res) => {
  const update = await viaCallback((done) => pool.query("UPDATE items SET note = ? WHERE id = ?", ["seen", 1], done));
  const [header] = await promisePool.execute("UPDATE items SET note = ? WHERE id = ?", ["again", 99]);
  res.json({ update, header: seen(header, undefined) });
});
app.get("/multi", async (_req, res) => {
  res.json(await viaCallback((done) => pool.query("SELECT name FROM items WHERE id = ?; UPDATE items SET note = note WHERE id = 2", [1], done)));
});
app.get("/errors", async (_req, res) => {
  const callback = await viaCallback((done) => connection.query("INSERT INTO items (id, name) VALUES (?, ?)", [1, "again"], done));
  let promise: unknown;
  try {
    await promiseConnection.execute("SELECT nope FROM items WHERE id = ?", [1]);
  } catch (error) {
    promise = failed(error);
  }
  res.json({ callback, promise });
});
app.post("/signup", async (req, res) => {
  const { email, password } = req.body as { email: string; password: string };
  const hash = createHash("sha256").update(password).digest("hex");
  const [made] = await promisePool.query("INSERT INTO accounts SET ?", { email, password_hash: hash });
  await promisePool.execute("INSERT INTO accounts (email, password_hash) VALUES (?, ?)", [email, hash]);
  res.json({ id: (made as mysql.ResultSetHeader).insertId > 0 });
});
app.listen(Number(process.env.PORT ?? "0"), "127.0.0.1");
