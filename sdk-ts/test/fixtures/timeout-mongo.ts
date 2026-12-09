// The shape of adoption trial 55 (decision 332): Express and MongoDB. POST
// /customers inserts a customer in `withTransaction` and reads it back.
// While `fsyncLock` holds the writes, the insert has no end. The file
// `fixed` names the fix: a timeout option of the driver, or a timer of the
// route. A timeout answers 503, as the trial app did. With mongodb 6 a
// `timeoutMS` of the client ends the insert and then the abort of
// `withTransaction`. A `timeoutMS` of the database, collection, or operation
// ends the insert, but the abort waits. From mongodb 7 `timeoutMS` has no
// effect.
import "../../src/register.ts";
import * as reproit from "../../src/index.ts";
import { existsSync, readFileSync } from "node:fs";

import express from "express";
import { MongoClient, type MongoClientOptions } from "mongodb";

const fix = existsSync("fixed") ? readFileSync("fixed", "utf8").trim() : "";
const OPTIONS: Record<string, MongoClientOptions> = {
  client: { timeoutMS: 500 },
  both: { timeoutMS: 500 },
  // A retryable write: the driver sends it twice, so it ends after 800 ms.
  socket: { socketTimeoutMS: 400 },
};
const client = new MongoClient(process.env.MONGO_URL ?? "", { serverSelectionTimeoutMS: 5_000, ...OPTIONS[fix] });
await client.connect();
const db = client.db(process.env.MONGO_DB, fix === "db" ? { timeoutMS: 500 } : {});
const customers = db.collection<{ name: string }>("customers55", fix === "collection" ? { timeoutMS: 500 } : {});

const app = express();
app.use(reproit.express());
app.get("/ready", (_request, response) => void response.json({ ok: true }));
app.post("/customers", async (_request, response) => {
  const session = client.startSession();
  let timer: NodeJS.Timeout | undefined;
  try {
    // A network error in a transaction is transient, so `withTransaction`
    // runs the callback again, past the crash. The socket fix writes alone.
    const write = fix === "socket" ? customers.insertOne({ name: "Ann" }) : session.withTransaction(async () => {
      const added = await customers.insertOne({ name: "Ann" }, { session, ...(fix === "operation" ? { timeoutMS: 500 } : {}) });
      await customers.findOne({ _id: added.insertedId }, { session });
    });
    // Each new timer spends the time to the crash (decision 240), so only
    // the route fix makes one.
    const late = (): Promise<never> => new Promise((_, reject) => {
      timer = setTimeout(() => reject(Object.assign(new Error("late"), { name: "MongoOperationTimeoutError" })), 1_000);
    });
    await (fix === "route" || fix === "both" ? Promise.race([write, late()]) : write);
    response.status(201).json({ ok: true });
  } catch (error) {
    const name = (error as Error).name;
    const timedOut = name === "MongoOperationTimeoutError" || name === "MongoNetworkTimeoutError";
    response.status(timedOut ? 503 : 500).json({ error: name });
  } finally {
    clearTimeout(timer);
    void session.endSession().catch(() => undefined);
  }
});
app.listen(Number(process.env.PORT ?? "0"), "127.0.0.1");
