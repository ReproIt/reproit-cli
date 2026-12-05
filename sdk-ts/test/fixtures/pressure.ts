// An app for the memory pressure test (decision 216). GET /grow draws a
// random number, makes the cgroup files report 95% of the limit, and holds
// the thread for three polls of the watch, all in one event loop turn. It
// never answers, so its operation stays unfinished.
import "../../src/register.ts";
import * as reproit from "../../src/index.ts";
import express from "express";
import { writeFileSync } from "node:fs";
import { join } from "node:path";

const group = process.env.REPROIT_MEMORY_CGROUP ?? "";
const app = express();
app.use(reproit.express());
app.get("/ready", (_req, res) => {
  res.send("ready");
});
app.get("/grow", () => {
  const drawn = Math.random();
  writeFileSync(join(group, "memory.current"), "950\n");
  // The watch sees the pressure while the records of this turn are queued.
  Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 150);
  // Not console.log: on Linux its first call reads FORCE_COLOR, an env
  // effect of the turn that the test does not expect.
  writeFileSync(join(group, "drawn"), String(drawn));
});
app.listen(Number(process.env.PORT ?? "0"), "127.0.0.1");
