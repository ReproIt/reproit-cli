// Decision 325: a password reset reads its row by a `uuid` token, and the
// app casts its text parameter (`$1::uuid`), as pg code often does. The JSON
// key `token` is a secret name and `birth_date` a person field, so the
// capture holds masks for both, also in the `uuid` and `date` columns. The
// bug: the reset throws after the read. The fix is a file named `fixed` in
// the working directory, so replay of the same source runs the new code. The
// read selects the token, because a cast binds no key (design "Seeded
// replay"), and seeded replay places a row only by a known key.
import "../../src/register.ts";
import * as reproit from "../../src/index.ts";
import Fastify from "fastify";
import { existsSync } from "node:fs";
import pg from "pg";

const pool = new pg.Pool({ connectionString: process.env.DATABASE_URL, max: 2 });
await pool.query(`CREATE TABLE IF NOT EXISTS resets (token uuid PRIMARY KEY, email text NOT NULL,
  birth_date date NOT NULL)`);

const app = Fastify();
await app.register(reproit.fastify);
app.get("/ready", () => ({ ok: true }));
app.post("/reset", async (request, reply) => {
  const { token } = request.body as { token: string };
  const sql = "SELECT token, email, birth_date FROM resets WHERE token = $1::uuid";
  const { rows } = await pool.query<{ email: string }>(sql, [token]);
  if (rows.length === 0) return reply.status(404).send({ error: "no such reset" });
  if (!existsSync("fixed")) throw new Error("the reset failed");
  return reply.send({ ok: true });
});
await app.listen({ port: Number(process.env.PORT ?? "0"), host: "127.0.0.1" });
