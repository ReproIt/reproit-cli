// Decision 260: a fix that adds a route (adoption trial 21). Fastify reads
// the clock and Math.random for each route that it adds, and pino stamps
// each line. GET /half/:n answers 500 for an odd n. The file `fixed` is the
// fix: it adds GET /version before the other routes, draws a startup token,
// and answers every n.
import "../../src/register.ts";
import * as reproit from "../../src/index.ts";
import Fastify from "fastify";
import { existsSync } from "node:fs";
import pino from "pino";

const fixed = existsSync("fixed");
const app = Fastify({ loggerInstance: pino() });
await app.register(reproit.fastify);
if (fixed) {
  const token = Buffer.from(crypto.getRandomValues(new Uint8Array(12))).toString("hex");
  app.get("/version", () => ({ version: 2, token }));
}
app.get("/ready", () => ({ ok: true }));
app.get<{ Params: { n: string } }>("/half/:n", (req, reply) => {
  const n = Number(req.params.n);
  if (n % 2 === 1 && !fixed) return reply.code(500).send("odd");
  return { half: Math.floor(n / 2) };
});
await app.listen({ host: "127.0.0.1", port: Number(process.env.PORT ?? "0") });
