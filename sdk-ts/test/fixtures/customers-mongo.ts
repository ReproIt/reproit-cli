// An Express app on MongoDB as in adoption trial 23 (decision 251). Each
// request starts an explicit session, so the driver's session pool holds
// what earlier requests left. The planted bug: the read after the insert
// uses a wrong filter, so it misses and the request fails. `fixed` in argv
// reads by `_id`. The fixed path then reads ENRICH_URL and calls the
// enrichment service, which the failed request never reached. The second
// argument is a prefix of the database name.
import "../../src/register.ts";
import * as reproit from "../../src/index.ts";
import express from "express";
import { MongoClient } from "mongodb";

const fixed = process.argv[2] === "fixed";
const client = new MongoClient(process.env.MONGO_URL ?? "mongodb://127.0.0.1:27017");
await client.connect();
const customers = client.db(`${process.argv[3] ?? ""}shop`).collection("customers");

const app = express();
app.use(reproit.express());
app.use(express.json());
app.get("/enrich-status", (_req, res) => {
  res.json({ configured: Boolean(process.env.ENRICH_URL) });
});
app.post("/customers", async (req, res) => {
  const session = client.startSession();
  try {
    const customer = { name: String((req.body as { name: unknown }).name) };
    const { insertedId } = await customers.insertOne(customer, { session });
    const filter = fixed ? { _id: insertedId } : { name: customer.name.toUpperCase() };
    const saved = await customers.findOne(filter, { session });
    if (!saved) throw new Error("customer readback query missed");
    const body = JSON.stringify({ id: insertedId.toHexString() });
    const headers = { "content-type": "application/json" };
    const response = await fetch(String(process.env.ENRICH_URL), { method: "POST", headers, body });
    res.status(201).json({ id: insertedId, enrichment: (await response.json()) as unknown });
  } finally {
    await session.endSession();
  }
});
app.listen(Number(process.env.PORT ?? "0"), "127.0.0.1");
