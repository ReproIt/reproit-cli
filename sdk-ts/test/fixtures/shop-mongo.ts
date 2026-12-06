// An Express app on MongoDB for the mongodb adapter test. Each route uses
// other driver calls, and the answer shows the JS types that the driver
// gave, so `same` in replay proves that the types came back. The planted
// bug: an order with no coupon fails the total. `fixed` in argv fixes it,
// and `refiltered` changes the query of the total instead. The second
// argument is a prefix of the database name, so runs on one server do not
// share data.
import "../../src/register.ts";
import * as reproit from "../../src/index.ts";
import express from "express";
import { Binary, Decimal128, Double, Int32, Long, MongoClient, MongoServerError, ObjectId, Timestamp } from "mongodb";

const mode = process.argv[2] ?? "";
const client = new MongoClient(process.env.MONGO_URL ?? "mongodb://127.0.0.1:27017");
await client.connect();
const db = client.db(`${process.argv[3] ?? ""}shop`);
const orders = db.collection("orders");
const users = db.collection("users");
const kinds = db.collection("kinds");
await Promise.all([orders.deleteMany({}), users.deleteMany({}), kinds.deleteMany({})]);
await orders.insertMany([
  { customer: "ann", price: 10.5, quantity: 2, coupon: { percent: 10 } },
  { customer: "ann", price: 4, quantity: 1, coupon: { percent: 0 } },
  { customer: "ann", price: 0.5, quantity: 3, coupon: null },
  { customer: "bob", price: 3, quantity: 1, coupon: { percent: 5 } },
  { customer: "bob", price: 1, quantity: 1, coupon: { percent: 50 } },
]);
await users.insertOne({ email: "carol.moss@corpmail.io", password: "hunter2-secret", name: "Carol" });
await kinds.insertOne({
  _id: new ObjectId("65a1b2c3d4e5f6a7b8c9d0e1"), when: new Date(Date.UTC(2024, 0, 2, 3, 4, 5, 6)),
  early: new Date(-86_400_000), amount: Decimal128.fromString("19.990"), big: Long.fromString("9007199254740993"),
  bytes: new Binary(Buffer.from("bytes"), 0), ts: new Timestamp({ t: 1_700_000_000, i: 3 }), pattern: /ab+c/i,
  int: new Int32(7), whole: new Double(3), half: 0.5, nothing: null, list: [1, "two", { three: 3 }], zebra: 1, apple: 2,
});

const typeOf = (value: unknown): string => (value === null ? "null" : typeof value === "object" ? value.constructor.name : typeof value);

const app = express();
app.use(reproit.express());
app.use(express.json());
app.get("/total/:customer", async (req, res) => {
  const filter = mode === "refiltered" ? { customer: req.params.customer, quantity: { $gt: 0 } } : { customer: req.params.customer };
  let total = 0;
  for await (const order of orders.find(filter).sort({ price: -1, _id: 1 }).batchSize(2)) {
    const coupon = order.coupon as { percent: number } | null;
    const percent = mode === "fixed" ? (coupon?.percent ?? 0) : (coupon as { percent: number }).percent;
    total += (order.price as number) * (order.quantity as number) * (1 - percent / 100);
  }
  res.json({ total });
});
app.get("/kinds", async (_req, res) => {
  const doc: Record<string, unknown> = (await kinds.findOne({})) ?? {};
  res.json({ keys: Object.keys(doc), types: Object.fromEntries(Object.entries(doc).map(([key, value]) => [key, typeOf(value)])), text: String(doc.big) });
});
app.post("/orders", async (req, res) => {
  const customer = String((req.body as { customer: string }).customer);
  const inserted = await orders.insertOne({ customer, price: 2, quantity: 1, coupon: null });
  const counted = await orders.countDocuments({ customer });
  res.json({ id: inserted.insertedId.toHexString(), type: typeOf(inserted.insertedId), acknowledged: inserted.acknowledged, counted });
});
app.post("/writes", async (_req, res) => {
  const many = await orders.insertMany([{ customer: "dan", price: 1 }, { customer: "dan", price: 2 }]);
  const updated = await orders.updateMany({ customer: "dan" }, { $inc: { price: 1 } });
  const one = await orders.updateOne({ customer: "dan", price: 2 }, { $set: { quantity: 4 } });
  const replaced = await orders.replaceOne({ customer: "dan", price: 3 }, { customer: "dan", price: 9 });
  const bumped = await orders.findOneAndUpdate({ customer: "dan" }, { $set: { seen: true } }, { returnDocument: "after", sort: { price: 1 } });
  const bulk = await orders.bulkWrite([{ insertOne: { document: { customer: "eve" } } }, { deleteMany: { filter: { customer: "eve" } } }]);
  const sums: unknown = await orders.aggregate([{ $match: { customer: "dan" } }, { $group: { _id: "$customer", sum: { $sum: "$price" } } }]).toArray();
  const deleted = await orders.deleteOne({ customer: "dan", price: 9 });
  const gone = await orders.deleteMany({ customer: "dan" });
  const counts = [many.insertedCount, updated.modifiedCount, one.matchedCount, replaced.modifiedCount, bulk.insertedCount, bulk.deletedCount];
  res.json({ counts, bumped: Boolean(bumped?.seen), bulk: typeOf(bulk), sums, deleted: deleted.deletedCount, gone: gone.deletedCount });
});
app.get("/duplicate", async (_req, res) => {
  try {
    await kinds.insertOne({ _id: new ObjectId("65a1b2c3d4e5f6a7b8c9d0e1") });
    res.json({ inserted: true });
  } catch (error) {
    const server = error as MongoServerError;
    res.status(409).json({ server: error instanceof MongoServerError, code: server.code, codeName: server.codeName ?? null });
  }
});
app.get("/bad-stage", async (_req, res) => {
  try {
    await orders.aggregate([{ $nope: {} }]).toArray();
    res.json({ ok: true });
  } catch (error) {
    const server = error as MongoServerError;
    res.status(400).json({ server: error instanceof MongoServerError, code: server.code, codeName: server.codeName });
  }
});
app.get("/user", async (req, res) => {
  const user = await users.findOne<{ name: string }>({ email: typeof req.query.email === "string" ? req.query.email : "" });
  res.json({ found: Boolean(user), name: user?.name });
});
app.listen(Number(process.env.PORT ?? "0"), "127.0.0.1");
