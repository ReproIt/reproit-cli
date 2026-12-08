// The shape of trial 33: Express and MongoDB. POST /customers/:id/rename
// updates the customer in a transaction. While another transaction holds
// the lock of that document, `withTransaction` retries the update. With the
// file `fixed`, the fix of decision 306: the update gives up after 2 s and
// answers 503.
import "../../src/register.ts";
import * as reproit from "../../src/index.ts";
import { existsSync } from "node:fs";

import express from "express";
import { MongoClient } from "mongodb";

const client = new MongoClient(process.env.MONGO_URL ?? "", { serverSelectionTimeoutMS: 5_000 });
await client.connect();
const customers = client.db(process.env.MONGO_DB).collection<{ _id: number; name: string }>("customers");

class Busy extends Error {}

const app = express();
app.use(reproit.express());
app.get("/ready", (_request, response) => void response.json({ ok: true }));
app.post("/customers/:id/rename", async (request, response) => {
  const deadline = existsSync("fixed") ? performance.now() + 2_000 : Infinity;
  const session = client.startSession();
  try {
    await session.withTransaction(async () => {
      if (performance.now() > deadline) throw new Busy("the customer stays locked");
      await customers.updateOne({ _id: Number(request.params.id) }, { $set: { name: "renamed" } }, { session });
    });
    response.json({ ok: true });
  } catch (error) {
    if (error instanceof Busy) response.status(503).json({ error: error.message });
    else response.status(500).json({ error: "rename failed" });
  } finally {
    await session.endSession();
  }
});
app.listen(Number(process.env.PORT ?? "0"), "127.0.0.1");
