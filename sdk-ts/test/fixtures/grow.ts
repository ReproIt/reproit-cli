// An app for the memory pressure replay test (decision 291), as in trial
// 30. GET /grow allocates in one event loop turn and never answers. In
// record mode it reports its memory in the cgroup files of the test, as a
// container cgroup does. It finds the folder as a file, not from the
// environment, which replay serves as recorded and masked. At CAP it stops
// and waits, so a replay with no limit holds the host's memory to CAP. With
// the file `fixed`, it stops at BOUND and answers 503.
import "../../src/register.ts";
import * as reproit from "../../src/index.ts";
import express from "express";
import { existsSync, writeFileSync } from "node:fs";
import { join } from "node:path";

const CHUNK_BYTES = 16 * 1024 * 1024;
const BOUND_CHUNKS = 4;
const CAP_BYTES = 1024 * 1024 * 1024;
const app = express();
app.use(reproit.express());
app.get("/ready", (_req, res) => {
  res.send("ready");
});
app.get("/grow", (_req, res) => {
  const held: Buffer[] = [];
  const chunk = Buffer.alloc(CHUNK_BYTES, 1);
  for (;;) {
    if (existsSync("fixed") && held.length >= BOUND_CHUNKS) {
      res.status(503).json({ error: "memory pressure" });
      return;
    }
    held.push(Buffer.from(chunk));
    const rss = process.memoryUsage.rss();
    if (existsSync("cgroup")) writeFileSync(join("cgroup", "memory.current"), `${rss}\n`);
    if (rss >= CAP_BYTES) for (;;) Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 1_000);
  }
});
app.listen(Number(process.env.PORT ?? "0"), "127.0.0.1");
