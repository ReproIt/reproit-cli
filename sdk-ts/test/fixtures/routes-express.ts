// Decision 260: a fix that adds a route, a middleware, and a log field.
// pino stamps each startup line. GET /half/:n answers 500 for an odd n. The
// file `fixed` is the fix: a header middleware, GET /version, an instance ID
// in the startup line, and one more startup line.
import "../../src/register.ts";
import * as reproit from "../../src/index.ts";
import express from "express";
import { randomUUID } from "node:crypto";
import { existsSync } from "node:fs";
import pino from "pino";

const fixed = existsSync("fixed");
const log = pino();
const app = express();
app.use(reproit.express());
if (fixed) {
  app.use((_req, res, next) => {
    res.setHeader("x-version", "2");
    next();
  });
  app.get("/version", (_req, res) => {
    res.json({ version: 2 });
  });
}
app.get("/ready", (_req, res) => {
  res.json({ ok: true });
});
app.get("/half/:n", (req, res) => {
  const n = Number(req.params.n);
  if (n % 2 === 1 && !fixed) {
    res.status(500).send("odd");
    return;
  }
  res.json({ half: Math.floor(n / 2) });
});
log.info(fixed ? { instance: randomUUID() } : {}, "routes ready");
if (fixed) log.info("version route added");
app.listen(Number(process.env.PORT ?? "0"), "127.0.0.1");
