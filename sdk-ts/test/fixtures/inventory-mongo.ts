// An Express app on MongoDB for the seeded replay test (decision 228). The
// items come from outside the app, as in production, and the app makes its
// own index at startup. The planted bug: a reservation adds the quantity to
// the stock instead of taking it away, so the check after the update fails.
// `fixed` in argv changes the update. The second argument is a prefix of
// the database name, so runs on one server do not share data.
import "../../src/register.ts";
import * as reproit from "../../src/index.ts";
import express from "express";
import { MongoClient, ObjectId } from "mongodb";

interface Item {
  _id: ObjectId;
  sku: string;
  stock: number;
}

const fixed = process.argv[2] === "fixed";
const client = new MongoClient(process.env.MONGO_URL ?? "mongodb://127.0.0.1:27017");
await client.connect();
const items = client.db(`${process.argv[3] ?? ""}inventory`).collection<Item>("items");
await items.createIndex({ sku: 1 }, { unique: true });

const app = express();
app.use(reproit.express());
app.use(express.json());
app.get("/items", async (_req, res) => {
  const all = await items.find({}).sort({ sku: 1 }).batchSize(2).toArray();
  res.json(all.map((item) => ({ sku: item.sku, stock: item.stock })));
});
app.post("/reserve/:id", async (req, res) => {
  const _id = new ObjectId(req.params.id);
  const quantity = Number((req.body as { quantity: unknown }).quantity);
  const before = await items.findOne({ _id });
  if (!before) {
    res.status(404).json({ error: "no such item" });
    return;
  }
  await items.updateOne({ _id }, { $inc: { stock: fixed ? -quantity : quantity } });
  const after = await items.findOne({ _id });
  if (after?.stock !== before.stock - quantity) throw new Error(`the stock is ${after?.stock}, not ${before.stock - quantity}`);
  res.json({ sku: after.sku, stock: after.stock });
});
app.listen(Number(process.env.PORT ?? "0"), "127.0.0.1");
