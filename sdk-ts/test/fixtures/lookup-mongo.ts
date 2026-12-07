// An Express app on MongoDB as in adoption trial 26 (decision 268). The
// planted bug: the lookup by email filters by `emailAddress`, a field that
// no customer has, so it misses and the request fails. `fixed` in argv
// filters by `email`. The second argument is a prefix of the database name.
import "../../src/register.ts";
import * as reproit from "../../src/index.ts";
import express from "express";
import { MongoClient } from "mongodb";

const fixed = process.argv[2] === "fixed";
const client = new MongoClient(process.env.MONGO_URL ?? "mongodb://127.0.0.1:27017");
await client.connect();
const customers = client.db(`${process.argv[3] ?? ""}service`).collection("customers");

const app = express();
app.use(reproit.express());
app.get("/customers/by-email/:email", async (req, res) => {
  const email = req.params.email;
  const customer = await customers.findOne(fixed ? { email } : { emailAddress: email });
  if (!customer) throw new Error("customer lookup missed");
  res.json({ id: customer._id, plan: customer.plan as unknown });
});
app.listen(Number(process.env.PORT ?? "0"), "127.0.0.1");
