// An app whose target depends on in-memory state from a long history, for
// the prefix replay test. `variant.json` in the working directory changes
// the code between record and replay without a rebuild: `extra` makes /step
// draw one more random value (so its replay diverges), and `fixed` fixes
// /boom.
import "../../src/register.ts";
import * as reproit from "../../src/index.ts";
import express from "express";
import { existsSync, readFileSync } from "node:fs";

const variant = (existsSync("variant.json") ? JSON.parse(readFileSync("variant.json", "utf8")) : {}) as {
  extra?: boolean;
  fixed?: boolean;
};
let steps = 0;
const app = express();
app.use(reproit.express());
app.get("/step", (_req, res) => {
  steps += 1;
  const ids = [crypto.randomUUID()];
  if (variant.extra) ids.push(crypto.randomUUID());
  res.json({ steps, ids });
});
app.get("/boom", (_req, res) => {
  if (steps > 0 && !variant.fixed) throw new Error(`boom after ${steps} steps`);
  res.json({ steps });
});
app.listen(Number(process.env.PORT ?? "0"), "127.0.0.1");
