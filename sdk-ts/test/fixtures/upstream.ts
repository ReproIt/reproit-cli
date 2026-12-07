// Calls to an upstream that never answers (decision 240): GET /upstream
// sends fetch with `AbortSignal.timeout`, fetch with an AbortController that
// a timer aborts, and http.request with the `timeout` option, all at once.
// The fix is a file named `fixed` in the working directory: it gives each
// call a limit of 300 ms. Replay adds up the delays of new timers in a crash
// target, so the three limits together stay under the wait. The answer is 200 only when each call ended as Node.js
// ends it at its limit.
import "../../src/register.ts";
import * as reproit from "../../src/index.ts";
import express from "express";
import { existsSync } from "node:fs";
import http from "node:http";

const upstream = process.env.UPSTREAM_URL ?? "";
const EXPECTED = "TimeoutError,AbortError,upstream timeout";

function requested(timeout: number | undefined): Promise<unknown> {
  return new Promise((resolve, reject) => {
    const request = http.request(`${upstream}/c`, timeout === undefined ? {} : { timeout }, resolve);
    request.on("timeout", () => request.destroy(new Error("upstream timeout")));
    request.on("error", reject);
    request.end();
  });
}

const app = express();
app.use(reproit.express());
app.get("/ready", (_req, res) => {
  res.send("ready");
});
app.get("/upstream", async (_req, res) => {
  const fixed = existsSync("fixed");
  const controller = new AbortController();
  if (fixed) setTimeout(() => controller.abort(), 300);
  const calls = [
    fetch(`${upstream}/a`, fixed ? { signal: AbortSignal.timeout(300) } : {}),
    fetch(`${upstream}/b`, { signal: controller.signal }),
    requested(fixed ? 300 : undefined),
  ];
  const ended = (await Promise.allSettled(calls)).map((result) => {
    if (result.status === "fulfilled") return "answered";
    const error = result.reason as Error;
    return error.name === "Error" ? error.message : error.name;
  });
  res.status(ended.join(",") === EXPECTED ? 200 : 500).send(ended.join(","));
});
app.listen(Number(process.env.PORT ?? "0"), "127.0.0.1");
