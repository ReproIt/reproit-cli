// Decision 253 with MongoDB. GET /orders/add/:sku inserts an order into a
// MongoDB that may not answer, so the insert waits. The fix is a file named
// `fixed` in the working directory: the insert asks the server to stop after
// 1 s (`maxTimeMS`), and a timeout gives a busy answer.
import "../../src/register.ts";
import * as reproit from "../../src/index.ts";
import express from "express";
import { MongoClient } from "mongodb";
import { existsSync } from "node:fs";

const client = new MongoClient(process.env.MONGO_URL ?? "", { serverSelectionTimeoutMS: 60_000 });
const orders = client.db("shop").collection<{ sku: string }>("orders");

const app = express();
app.use(reproit.express());
app.get("/ready", (_req, res) => {
  res.send("ready");
});
app.get("/orders/add/:sku", async (req, res) => {
  try {
    const options = existsSync("fixed") ? { maxTimeMS: 1_000 } : {};
    const { insertedId } = await orders.insertOne({ sku: req.params.sku }, options);
    res.send(insertedId.toHexString());
  } catch {
    res.status(423).send("busy, try again");
  }
});
app.listen(Number(process.env.PORT ?? "0"), "127.0.0.1");
