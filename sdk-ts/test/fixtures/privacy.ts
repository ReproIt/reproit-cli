// The app of privacy.test.ts. A login takes a body with `[redact] fields`
// values, and calls an upstream with an environment secret in its URL and in
// a secret header, and signs with it. `/quit` exits with code 0 a moment later, so the
// capture of its own new path is uploaded first.
import "../../src/register.ts";
import * as reproit from "../../src/index.ts";
import express from "express";
import jwt from "jsonwebtoken";

const app = express();
app.use(reproit.express());
app.use(express.json());
app.post("/login", async (req, res) => {
  const key = process.env.PRIVACY_API_TOKEN ?? "";
  const upstream = await fetch(`${process.env.PRIVACY_UPSTREAM}/check?key=${key}`, { headers: { "x-api-key": key } });
  const answer = (await upstream.json()) as { email?: string };
  // A crypto call stores the digest of its key, which only a scan finds.
  jwt.sign({ sub: "7" }, key, { noTimestamp: true });
  const body = req.body as { fail?: boolean };
  res.status(body.fail ? 500 : 200).json({ checked: answer.email !== undefined });
});
app.get("/quit", (_req, res) => {
  res.on("finish", () => setTimeout(() => process.exit(0), 500));
  res.json({ ok: true });
});
app.listen(Number(process.env.PORT), "127.0.0.1");
