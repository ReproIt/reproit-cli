// The shape of trial 31: Fastify with a body limit above the capture limit
// of 256 KiB. POST /customers fails with 500. When the file `hold` exists,
// it waits until the test kills the process.
import "../../src/register.ts";
import * as reproit from "../../src/index.ts";
import Fastify from "fastify";
import { existsSync } from "node:fs";

const HOLD_MS = 600_000;

const app = Fastify({ bodyLimit: 4 * 1024 * 1024 });
await app.register(reproit.fastify);
app.get("/ready", () => ({ ok: true }));
app.post("/customers", async (_request, reply) => {
  if (existsSync("hold")) await new Promise((resolve) => setTimeout(resolve, HOLD_MS));
  return reply.code(500).send({ error: "customer creation failed" });
});
await app.listen({ host: "127.0.0.1", port: Number(process.env.PORT ?? "0") });
