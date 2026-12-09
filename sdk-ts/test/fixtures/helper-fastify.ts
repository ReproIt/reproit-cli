// Decision 331 (trial 53): an app that serves a helper HTTP server in the
// same process, and listens with it first. GET /debug/throw always throws.
// With a file `helper-first`, the helper listens before the plugin is registered.
import "../../src/register.ts";
import * as reproit from "../../src/index.ts";
import Fastify from "fastify";
import { existsSync } from "node:fs";
import { createServer } from "node:http";
import { join } from "node:path";

// A pipe, so the test port file names the app port, not this one.
const where = process.platform === "win32" ? `\\\\.\\pipe\\reproit-helper-${process.pid}` : join(process.cwd(), "helper.sock");

const helper = createServer((_request, response) => {
  response.writeHead(200, { "content-type": "application/json" });
  response.end(JSON.stringify({ riskScore: 7 }));
});
const early = existsSync("helper-first");
if (early) helper.listen(where);
const app = Fastify({ logger: true });
await app.register(reproit.fastify);
if (!early) helper.listen(where);
// Async with no await, as in the trial app.
// eslint-disable-next-line @typescript-eslint/require-await
app.get("/debug/throw", async () => {
  throw new Error("intentional trial failure");
});
await app.listen({ host: "127.0.0.1", port: Number(process.env.PORT ?? "0") });
