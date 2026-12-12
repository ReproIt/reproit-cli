// An app that loads its database driver in a request, not at start. The SDK
// hooks a driver when the app loads it, so GET /answer records its query and
// replay serves it. GET /loaded names the drivers and the hooked libraries
// that are loaded, and `undici` when fetch is (decision 357). With
// `via=require` the app loads pg with `require`, else with `import`. The
// app never accepts the answer, so each GET /answer fails.
import "../../src/register.ts";
import * as reproit from "../../src/index.ts";
import express from "express";
import { createRequire } from "node:module";

type Pg = typeof import("pg").default;

const DRIVERS = ["pg", "mysql2", "mongodb", "redis", "@redis/client", "ioredis", "jsonwebtoken", "pino", "winston"];
const require = createRequire(import.meta.url);

async function loadPg(via: unknown): Promise<Pg> {
  if (via === "require") return require("pg") as Pg;
  return (await import("pg")).default;
}

const app = express();
app.use(reproit.express());
app.get("/loaded", (_req, res) => {
  const files = Object.keys(require.cache).map((file) => file.replaceAll("\\", "/"));
  const loaded = DRIVERS.filter((name) => files.some((file) => file.includes(`/node_modules/${name}/`)));
  const internal = (process as unknown as { moduleLoadList: string[] }).moduleLoadList;
  res.json(internal.some((name) => name.includes("undici")) ? [...loaded, "undici"] : loaded);
});
app.get("/answer", async (req, res) => {
  const pg = await loadPg(req.query.via);
  const client = new pg.Client({ connectionString: process.env.DATABASE_URL });
  await client.connect();
  const { rows } = await client.query<{ answer: number }>("SELECT 41 + 1 AS answer");
  await client.end();
  res.status(500).json({ error: `the answer ${rows[0]?.answer} is not accepted` });
});
app.listen(Number(process.env.PORT ?? "0"), "127.0.0.1");
