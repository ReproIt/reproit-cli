// Trial 22 (decision 252) in Node.js. POST /customers logs an error and
// answers 200 for the customer `log-bug`, and calls a webhook for any other
// name. POST /status, /exception, and /logged call the webhook and then
// fail as the route says: a 500, an exception, or an error log. The file
// `v2` changes the call and not the bug. The file `fixed` is the fix.
// POST /degraded and /welcome are the error log routes of trial 33.
import "../../src/register.ts";
import * as reproit from "../../src/index.ts";
import express from "express";
import { existsSync } from "node:fs";

/** A closed port: the recorded call gets an error at once. */
const WEBHOOK = "http://127.0.0.1:9/notify";

/** Sends `body` to the webhook. The app ignores a failed call, as the
 * trial app did. */
async function notify(body: string): Promise<void> {
  await fetch(WEBHOOK, { method: "POST", body }).catch(() => undefined);
}

const app = express();
app.use(reproit.express());
app.use(express.json());
app.post("/customers", async (req, res) => {
  if ((req.body as { name?: string }).name === "log-bug") {
    console.error("notification dispatch failed, returning success anyway");
    res.json({ ok: true });
    return;
  }
  await notify("1");
  res.json({ id: 1 });
});
for (const kind of ["status", "exception", "logged"]) {
  app.post(`/${kind}`, async (_req, res) => {
    // No space, so the body stays raw and replay sees the change.
    await notify(`${kind}-${existsSync("v2") ? "v2" : "v1"}`);
    if (existsSync("fixed")) {
      res.send("sent");
      return;
    }
    if (kind === "status") {
      res.status(500).send("not sent");
      return;
    }
    if (kind === "exception") throw new Error("dispatch failed");
    console.error("notification dispatch failed");
    res.send("sent");
  });
}
// Trial 33 (decision 305): a dependency is down. The bug answers 200 with an
// error log. The fix in `bounded` answers 503 and keeps the log on purpose.
app.post("/degraded", (_req, res) => {
  console.error("upstream unavailable");
  res.status(existsSync("bounded") ? 503 : 200).send("ok: false");
});
// Trial 33: a write answers 201 and logs that its welcome email failed. The
// team states that both are correct.
app.post("/welcome", (_req, res) => {
  console.error("customer welcome email failed");
  res.status(201).send("created");
});
app.listen(Number(process.env.PORT ?? "0"), "127.0.0.1");
