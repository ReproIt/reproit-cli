// The shape of adoption trials 26 and 30 (MongoDB, decision 293). POST
// /signup/unique and /signup/plain insert a customer and read it back. The planted bug: the
// read filters `_id` by the email, so it misses and the request fails.
// `fixed` in argv reads by `email`. `signup_unique` has a unique index on
// `email`, which the startup makes, and `signup_plain` has none. The second
// argument is a prefix of the database name.
import "../../src/register.ts";
import * as reproit from "../../src/index.ts";
import express from "express";
import { MongoClient } from "mongodb";

const fixed = process.argv[2] === "fixed";
const client = new MongoClient(process.env.MONGO_URL ?? "mongodb://127.0.0.1:27017");
await client.connect();
const database = client.db(`${process.argv[3] ?? ""}signup`);
await database.collection("signup_unique").createIndex({ email: 1 }, { unique: true });

const app = express();
app.use(reproit.express());
app.use(express.json());
async function signup(collection: string, body: unknown): Promise<object | null> {
  const customers = database.collection<{ name: string; email: string }>(collection);
  const { name, email } = body as { name: string; email: string };
  await customers.insertOne({ name, email });
  return customers.findOne(fixed ? { email } : ({ _id: email } as object));
}
// Two routes that fail in two places, so each failure has its own capture.
app.post("/signup/unique", async (req, res) => {
  const found = await signup("signup_unique", req.body);
  if (!found) throw new Error("the new customer was not found");
  res.json(found);
});
app.post("/signup/plain", async (req, res) => {
  const found = await signup("signup_plain", req.body);
  if (!found) throw new TypeError("the new customer was not found");
  res.json(found);
});
app.listen(Number(process.env.PORT ?? "0"), "127.0.0.1");
