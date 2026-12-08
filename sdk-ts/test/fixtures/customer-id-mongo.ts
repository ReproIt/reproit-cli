// An Express app on MongoDB as in adoption trial 41 (decision 311). The
// planted bug: the lookup by id also asks for `enabled: true`, which the
// customer lacks, so it misses and the request fails. `string` in argv drops
// that predicate but filters `_id` by the id as a string, which matches no
// ObjectId. `fixed` filters by the ObjectId. The second argument is a prefix
// of the database name.
import "../../src/register.ts";
import * as reproit from "../../src/index.ts";
import express from "express";
import { MongoClient, ObjectId } from "mongodb";

const mode = process.argv[2];
const client = new MongoClient(process.env.MONGO_URL ?? "mongodb://127.0.0.1:27017");
await client.connect();
const customers = client.db(`${process.argv[3] ?? ""}crm`).collection("customers");

const app = express();
app.use(reproit.express());
app.get("/customers/:id", async (req, res) => {
  const id = req.params.id;
  const filters = { buggy: { _id: new ObjectId(id), enabled: true }, string: { _id: id } };
  const filter = filters[mode as keyof typeof filters] ?? { _id: new ObjectId(id) };
  const customer = await customers.findOne(filter as object);
  if (!customer) throw new Error("customer id lookup missed");
  res.json({ id: customer._id, name: customer.name as unknown });
});
app.listen(Number(process.env.PORT ?? "0"), "127.0.0.1");
