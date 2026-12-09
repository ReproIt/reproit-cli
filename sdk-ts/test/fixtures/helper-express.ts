// Decision 331: the trial 53 shape with Express. A helper HTTP server in the
// same process listens first, and GET /debug/throw always throws.
import "../../src/register.ts";
import * as reproit from "../../src/index.ts";
import express from "express";
import { createServer } from "node:http";
import { join } from "node:path";

// A pipe, so the test port file names the app port, not this one.
const where = process.platform === "win32" ? `\\\\.\\pipe\\reproit-helper-${process.pid}` : join(process.cwd(), "helper.sock");

const helper = createServer((_request, response) => {
  response.writeHead(200, { "content-type": "application/json" });
  response.end(JSON.stringify({ riskScore: 7 }));
});
helper.listen(where);
const app = express();
app.use(reproit.express());
app.get("/debug/throw", () => {
  throw new Error("intentional trial failure");
});
app.listen(Number(process.env.PORT ?? "0"), "127.0.0.1");
