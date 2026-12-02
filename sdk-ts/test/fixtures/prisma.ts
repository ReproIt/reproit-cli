// An app that queries Postgres through Prisma's pg driver adapter, for the
// compat test of @prisma/adapter-pg. The adapter calls the hooked `pg`, which
// the app installs too: before 6.11 it is a peer dependency of the adapter.
import "../../src/register.ts";
import * as reproit from "../../src/index.ts";
import express from "express";

interface Adapter {
  queryRaw(query: { sql: string; args: unknown[]; argTypes: unknown[] }): Promise<{ rows: unknown[][] }>;
}
type Factory = new (config: { connectionString?: string }) => { connect(): Promise<Adapter> };

// The package is not a dev dependency: the compat runner installs it.
const name = "@prisma/adapter-pg";
const { PrismaPg } = (await import(name)) as { PrismaPg: Factory };
const adapter = await new PrismaPg({ connectionString: process.env.DATABASE_URL }).connect();

const app = express();
app.use(reproit.express());
app.get("/todos", async (_req, res) => {
  const sql = "SELECT id, title FROM todos ORDER BY id";
  res.json((await adapter.queryRaw({ sql, args: [], argTypes: [] })).rows);
});
app.listen(Number(process.env.PORT ?? "0"), "127.0.0.1");
