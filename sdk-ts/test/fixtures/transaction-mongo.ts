// The shape of adoption trial 47 (decision 328): Express and MongoDB. POST
// /customers makes an ObjectId inside the `withTransaction` callback and
// inserts it. While `fsyncLock` holds the writes, the insert ends with
// LockTimeout, and the abort of the driver waits. With the file `fixed`,
// the app gives up after 2 s and answers 503.
import "../../src/register.ts";
import * as reproit from "../../src/index.ts";
import { existsSync } from "node:fs";

import express from "express";
import { MongoClient, ObjectId } from "mongodb";

const client = new MongoClient(process.env.MONGO_URL ?? "", { serverSelectionTimeoutMS: 5_000 });
await client.connect();
const customers = client.db(process.env.MONGO_DB).collection<{ _id: ObjectId; name: string }>("added");

const app = express();
app.use(reproit.express());
app.get("/ready", (_request, response) => void response.json({ ok: true }));
app.post("/customers", async (_request, response) => {
  const session = client.startSession();
  const write = session.withTransaction(async () => {
    await customers.insertOne({ _id: new ObjectId(), name: "Ann" }, { session });
  });
  let timer: NodeJS.Timeout | undefined;
  const late = new Promise<"late">((resolve) => (timer = setTimeout(() => resolve("late"), 2_000)));
  try {
    const ended = await (existsSync("fixed") ? Promise.race([write, late]) : write);
    if (ended === "late") response.status(503).json({ error: "the customer store is busy" });
    else response.status(201).json({ ok: true });
  } catch {
    response.status(500).json({ error: "add failed" });
  } finally {
    clearTimeout(timer);
    void session.endSession().catch(() => undefined);
  }
});
app.listen(Number(process.env.PORT ?? "0"), "127.0.0.1");
