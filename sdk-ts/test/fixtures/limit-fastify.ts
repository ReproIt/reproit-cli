// Trial 69 (decision 434): Fastify refuses a body above its `bodyLimit` from
// its length (413). The mask of the part that it read is 41 bytes, and replay
// sent only those, so Fastify parsed them in place of the refusal, and the
// failure after it diverged. The app treats invalid JSON, a body that it
// read, apart from a body that it refused: it reads a setting. POST /orders answers 503 and logs the
// error. With the file `fixed`, it answers 201.
import "../../src/register.ts";
import * as reproit from "../../src/index.ts";
import Fastify from "fastify";
import { existsSync } from "node:fs";

const app = Fastify({ logger: true, bodyLimit: 1024 });
await app.register(reproit.fastify);
app.setErrorHandler((error: { code?: string }, request, reply) => {
  if (error.code === "FST_ERR_CTP_INVALID_JSON_BODY") request.log.warn({ help: process.env.JSON_HELP_URL }, "invalid JSON");
  return reply.send(error);
});
app.get("/ready", () => ({ ok: true }));
app.post("/orders", async (request, reply) => {
  if (existsSync("fixed")) return reply.code(201).send({ ok: true });
  request.log.error({ order: request.body }, "order create failed");
  return reply.code(503).send({ error: "order_create_failed" });
});
await app.listen({ host: "127.0.0.1", port: Number(process.env.PORT ?? "0") });
