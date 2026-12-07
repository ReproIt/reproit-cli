// Decision 266 (trial 26): a crash target whose recording ends before the
// crash. GET /customers/new/:name reads the clock and makes an ObjectId,
// then inserts into a MongoDB that may not answer. With
// REPROIT_MEMORY_CGROUP set, the request first makes memory pressure, so the
// capture holds the request up to that point. GET /partner/check reads the
// clock and calls a partner that may not answer.
import "../../src/register.ts";
import * as reproit from "../../src/index.ts";
import express from "express";
import { MongoClient, ObjectId } from "mongodb";
import { existsSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";

const client = new MongoClient(process.env.MONGO_URL ?? "", { serverSelectionTimeoutMS: 60_000 });
const customers = client.db("service").collection<{ _id: ObjectId; name: string; at: number }>("customers");
const group = process.env.REPROIT_MEMORY_CGROUP;

const app = express();
app.use(reproit.express());
app.get("/ready", (_req, res) => {
  res.send("ready");
});
app.get("/customers/new/:name", async (req, res) => {
  const at = Date.now();
  const _id = new ObjectId();
  // Replay reads the masked path of the group, which names no folder.
  if (group && existsSync(group)) {
    // 96% of the limit, held for three polls of the watch (decision 216).
    const max = Number(readFileSync(join(group, "memory.max"), "utf8"));
    writeFileSync(join(group, "memory.current"), `${Math.ceil(max * 0.96)}\n`);
    Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 150);
    writeFileSync(join(group, "memory.current"), "100\n");
  }
  try {
    await customers.insertOne({ _id, name: req.params.name, at });
    res.status(201).send(_id.toHexString());
  } catch {
    res.status(500).send("not added");
  }
});
app.get("/partner/check", async (_req, res) => {
  const at = Date.now();
  const response = await fetch(process.env.PARTNER_URL ?? "");
  res.status(response.ok ? 200 : 502).send(String(at));
});
app.listen(Number(process.env.PORT ?? "0"), "127.0.0.1");
