// The signup app of redaction.test.ts, shaped like the adoption trial. A
// signup bcrypt-hashes the password and INSERTs it with a generated reset
// code as positional parameters. A login reads the row and compares the
// password with the stored hash. `/quit` exits with code 0 a moment later.
import "../../src/register.ts";
import * as reproit from "../../src/index.ts";
import express from "express";
import pg from "pg";

// bcrypt has no types, and the SDK has no dependency on them.
interface Bcrypt {
  hash(password: string, rounds: number): Promise<string>;
  compare(password: string, hash: string): Promise<boolean>;
}
const library = "bcrypt";
const bcrypt = ((await import(library)) as { default: Bcrypt }).default;

const pool = new pg.Pool({ connectionString: process.env.DATABASE_URL });
const app = express();
app.use(reproit.express());
app.use(express.json());
app.post("/signup", async (req, res) => {
  const { email, password } = req.body as { email: string; password: string };
  const hash = await bcrypt.hash(password, 4);
  const code = Math.random().toString(36).slice(2, 10);
  const sql = "INSERT INTO accounts (email, password_hash, reset_code) VALUES ($1, $2, $3) RETURNING id";
  const { rows } = await pool.query(sql, [email, hash, code]);
  res.status(201).json({ id: (rows[0] as { id: number }).id });
});
app.post("/login", async (req, res) => {
  const { email, password } = req.body as { email: string; password: string };
  const { rows } = await pool.query("SELECT * FROM accounts WHERE email = $1 ORDER BY id DESC", [email]);
  const user = rows[0] as { password_hash: string } | undefined;
  const valid = user !== undefined && (await bcrypt.compare(password, user.password_hash));
  res.status(valid ? 200 : 401).json({ valid });
});
app.get("/quit", (_req, res) => {
  res.on("finish", () => setTimeout(() => process.exit(0), 500));
  res.json({ ok: true });
});
app.listen(Number(process.env.PORT), "127.0.0.1");
