// Six routes that each make one Redis call, for the test of seeded turns
// when more operations wait than libuv has threads.
import "../../src/register.ts";
import * as reproit from "../../src/index.ts";
import express from "express";
import { createClient } from "redis";

const cache = createClient({ url: process.env.REDIS_URL });
await cache.connect();

const app = express();
app.use(reproit.express());
// One route each, so each is a new path and is captured.
for (const name of ["a", "b", "c", "d", "e", "f"]) {
  app.get(`/${name}`, async (_req, res) => {
    res.json({ name, cached: await cache.get(`turn:${name}`) });
  });
}
app.listen(Number(process.env.PORT ?? "0"), "127.0.0.1");
