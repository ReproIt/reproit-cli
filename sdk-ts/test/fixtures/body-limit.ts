// The shape of the OOM kills of adoption trials 41 and 52 (decision 328):
// Express reads a JSON body. The process is killed after the headers of a
// request and before its body. With the file `fixed`, the app refuses a
// body above 64 KiB from its length, before it reads the body.
import "../../src/register.ts";
import * as reproit from "../../src/index.ts";
import { existsSync } from "node:fs";

import express from "express";

const LIMIT_BYTES = 64 * 1024;

const app = express();
app.use(reproit.express());
app.get("/ready", (_request, response) => void response.send("ready"));
app.use((request, response, next) => {
  const large = Number(request.headers["content-length"]) > LIMIT_BYTES;
  if (existsSync("fixed") && large) response.status(413).json({ error: "body too large" });
  else next();
});
app.use(express.json({ limit: "1mb" }));
app.post("/notes", (request, response) => {
  const note = request.body as { text?: unknown };
  if (typeof note.text !== "string") response.status(400).json({ error: "text is required" });
  else response.status(201).json({ bytes: note.text.length });
});
app.listen(Number(process.env.PORT ?? "0"), "127.0.0.1");
