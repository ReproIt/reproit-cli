// Two routes that each finish only after both started, for the concurrent
// replay test. Run one at a time, the first never finishes.
import "../../src/register.ts";
import * as reproit from "../../src/index.ts";
import express from "express";

const arrived = new Set<string>();
let release: () => void = () => {};
const both = new Promise<void>((resolve) => (release = resolve));

const app = express();
app.use(reproit.express());
// Two routes, so each is a new path and both are captured.
for (const name of ["left", "right"]) {
  app.get(`/${name}`, async (_req, res) => {
    arrived.add(name);
    if (arrived.size === 2) release();
    await both;
    res.json({ met: [...arrived].sort() });
  });
}
app.listen(Number(process.env.PORT ?? "0"), "127.0.0.1");
