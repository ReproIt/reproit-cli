// The shape of trial 33: Express and MongoDB. POST /customers/:id/rename
// updates the customer in a transaction. While another transaction holds
// the lock of that document, `withTransaction` retries the update.
import "../../src/register.ts";
import * as reproit from "../../src/index.ts";
import express from "express";
import { MongoClient } from "mongodb";

const client = new MongoClient(process.env.MONGO_URL ?? "", { serverSelectionTimeoutMS: 5_000 });
await client.connect();
const customers = client.db(process.env.MONGO_DB).collection<{ _id: number; name: string }>("customers");

const app = express();
app.use(reproit.express());
app.get("/ready", (_request, response) => void response.json({ ok: true }));
app.post("/customers/:id/rename", async (request, response) => {
  const session = client.startSession();
  try {
    await session.withTransaction(async () => {
      await customers.updateOne({ _id: Number(request.params.id) }, { $set: { name: "renamed" } }, { session });
    });
    response.json({ ok: true });
  } catch {
    response.status(500).json({ error: "rename failed" });
  } finally {
    await session.endSession();
  }
});
app.listen(Number(process.env.PORT ?? "0"), "127.0.0.1");
