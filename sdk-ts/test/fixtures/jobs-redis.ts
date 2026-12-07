// Decision 253 with ioredis. GET /jobs/next waits for a job with BLPOP, and
// GET /sessions/:id reads a session from a Redis that may not answer. A call
// that waits at a crash is pending. The fix is a file named `fixed` in the
// working directory: BLPOP gives up after 1 s, and so does every command of
// the client (`commandTimeout`). Either gives a busy answer.
import "../../src/register.ts";
import * as reproit from "../../src/index.ts";
import express from "express";
import { Redis } from "ioredis";
import { existsSync } from "node:fs";

const fixed = existsSync("fixed");
const redis = new Redis(process.env.REDIS_URL ?? "", fixed ? { commandTimeout: 1_000 } : {});

const app = express();
app.use(reproit.express());
app.get("/ready", (_req, res) => {
  res.send("ready");
});
app.get("/jobs/next", async (_req, res) => {
  try {
    const job = await redis.blpop("jobs", fixed ? 1 : 0);
    if (job) res.send(job[1]);
    else res.status(423).send("no job yet, try again");
  } catch {
    res.status(423).send("busy, try again");
  }
});
app.get("/sessions/:id", async (req, res) => {
  try {
    res.send((await redis.get(`session:${req.params.id}`)) ?? "none");
  } catch {
    res.status(423).send("busy, try again");
  }
});
app.listen(Number(process.env.PORT ?? "0"), "127.0.0.1");
