// Prisma through @prisma/adapter-pg is recorded by the pg hook and replays.
// Postgres runs in Docker.
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { after, test } from "node:test";

import { recordThenCheck } from "./record.ts";

const NAME = `reproit-compat-pg-${process.pid}`;

function docker(...args: string[]): string {
  const result = spawnSync("docker", args, { encoding: "utf8" });
  if (result.status !== 0) throw new Error(`docker ${args.join(" ")}: ${result.stderr}`);
  return result.stdout.trim();
}

async function startPostgres(): Promise<number> {
  docker("run", "-d", "--rm", "--name", NAME, "-e", "POSTGRES_USER=compat", "-e", "POSTGRES_DB=compat",
    "-e", "POSTGRES_HOST_AUTH_METHOD=trust", "-p", "127.0.0.1::5432", "postgres:17-alpine");
  const port = Number(docker("port", NAME, "5432/tcp").split("\n")[0]?.split(":").pop());
  // The image restarts the server after its init scripts. A TCP check
  // passes only after the final start.
  for (let attempt = 0; attempt < 120; attempt += 1) {
    if (spawnSync("docker", ["exec", NAME, "pg_isready", "-h", "127.0.0.1", "-U", "compat"]).status === 0) return port;
    await new Promise((resolve) => setTimeout(resolve, 250));
  }
  throw new Error("Postgres did not start");
}

after(() => {
  spawnSync("docker", ["rm", "-f", "-v", NAME], { stdio: "ignore" });
});

void test("@prisma/adapter-pg: record, then replay a query", async () => {
  const port = await startPostgres();
  const create = "CREATE TABLE todos (id int PRIMARY KEY, title text NOT NULL); INSERT INTO todos VALUES (1, 'write'), (2, 'test')";
  docker("exec", NAME, "psql", "-h", "127.0.0.1", "-U", "compat", "-d", "compat", "-c", create);
  const env = { DATABASE_URL: `postgres://compat@127.0.0.1:${port}/compat` };
  const capture = await recordThenCheck("prisma.ts", ["@prisma/adapter-pg", "pg"], "/todos", { env });
  assert.ok(capture.includes("SELECT id, title FROM todos ORDER BY id"), "the query was not recorded");
});
