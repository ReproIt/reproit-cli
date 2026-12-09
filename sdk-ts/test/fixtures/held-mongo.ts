// The shape of adoption trial 55 (decision 333): Express and MongoDB. POST
// /customers inserts a customer and reads it back in `withTransaction`,
// then sends an event to a partner. While the file `hold` exists, the
// request waits after the commit, so a memory pressure report cuts it there.
// A file check is not recorded, so replay does not wait. With the file
// `fixed`, the app answers 503 after the commit and sends no event.
import "../../src/register.ts";
import * as reproit from "../../src/index.ts";
import { existsSync } from "node:fs";

import express from "express";
import { MongoClient } from "mongodb";

const client = new MongoClient(process.env.MONGO_URL ?? "", { serverSelectionTimeoutMS: 5_000 });
await client.connect();
const customers = client.db(process.env.MONGO_DB).collection<{ name: string; createdAt: Date }>("customers");

const app = express();
app.use(reproit.express());
app.use(express.json());
app.get("/ready", (_request, response) => void response.json({ ok: true }));
app.post("/customers", async (request, response) => {
  const { name } = request.body as { name?: string };
  const session = client.startSession();
  try {
    let id = "";
    await session.withTransaction(async () => {
      const result = await customers.insertOne({ name: name ?? "", createdAt: new Date() }, { session });
      const found = await customers.findOne({ _id: result.insertedId }, { session });
      id = String(found?._id);
    });
    while (existsSync("hold")) await new Promise((resolve) => setImmediate(resolve));
    if (existsSync("fixed")) {
      response.status(503).json({ error: "partner events are paused" });
      return;
    }
    const partner = await fetch(`${process.env.PARTNER_URL}/events`, {
      method: "POST", headers: { "content-type": "application/json" },
      body: JSON.stringify({ type: "customer.created", id }),
    });
    response.status(partner.ok ? 201 : 502).json({ id });
  } catch {
    response.status(500).json({ error: "customer creation failed" });
  } finally {
    await session.endSession();
  }
});
app.listen(Number(process.env.PORT ?? "0"), "127.0.0.1");
