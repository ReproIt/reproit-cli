// The app of redaction.test.ts, shaped like the adoption trial's login. A
// login reads the user row (`SELECT *`, with the password hash and a reset
// token) and signs a JWT with the row's email. `/me` takes the token as a
// query parameter and in custom auth headers, and verifies it. `/quit` exits
// with code 0 a moment later.
import "../../src/register.ts";
import * as reproit from "../../src/index.ts";
import express from "express";
import jwt from "jsonwebtoken";
import pg from "pg";

const pool = new pg.Pool({ connectionString: process.env.DATABASE_URL });
const key = process.env.LOGIN_JWT_SECRET ?? "";
const app = express();
app.use(reproit.express());
app.use(express.json());
app.post("/login", async (req, res) => {
  const { email } = req.body as { email: string };
  const { rows } = await pool.query("SELECT * FROM users WHERE email = $1", [email]);
  const user = rows[0] as { id: number; email: string } | undefined;
  if (!user) return void res.status(401).json({ error: "unknown user" });
  const token = jwt.sign({ sub: user.id, email: user.email }, key, { noTimestamp: true });
  res.json({ token });
});
app.get("/me", (req, res) => {
  const token = typeof req.query.access_token === "string" ? req.query.access_token : "";
  const claims = jwt.verify(token, key) as { email: string };
  const sameToken = req.get("x-access-token") === token;
  res.json({ email: claims.email, sameToken, session: Boolean(req.get("x-session-id")) });
});
app.get("/quit", (_req, res) => {
  res.on("finish", () => setTimeout(() => process.exit(0), 500));
  res.json({ ok: true });
});
app.listen(Number(process.env.PORT), "127.0.0.1");
