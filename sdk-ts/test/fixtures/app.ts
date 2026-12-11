// A small app for the record-then-replay test. It uses each hook that needs
// no outside service: the clock, timers, randomness, the environment, and
// secret crypto, under Express or Fastify.
import "../../src/register.ts";
import * as reproit from "../../src/index.ts";
import jwt from "jsonwebtoken";

async function work(): Promise<Record<string, unknown>> {
  const started = performance.now();
  const token = jwt.sign({ sub: "7" }, "fixture-key", { noTimestamp: true });
  const claims = jwt.verify(token, "fixture-key");
  const slow = new Promise((resolve) => setTimeout(() => resolve("slow"), 30));
  const fast = new Promise((resolve) => setTimeout(() => resolve("fast"), 5));
  return {
    now: Date.now(),
    date: new Date().toISOString(),
    random: Math.random(),
    id: crypto.randomUUID(),
    hasSecret: Boolean(process.env.FIXTURE_SECRET),
    hasDatabase: Boolean(process.env.DATABASE_URL),
    // Trial 16: a masked rate gave `NaN`, and `null` in JSON.
    priceCents: Math.round(1000 * (1 + Number(process.env.TAX_RATE))),
    claims,
    order: await Promise.all([slow, fast]),
    elapsed: performance.now() - started,
  };
}

/** A price from a long float in the request (decision 219): replay must
 * send the rate raw, or the price changes. */
function price(body: { rate?: number; quantity?: number; big?: string }): string {
  const rate = Number(body.rate);
  return `rate ${rate} big ${body.big} price ${rate * Number(body.quantity)}`;
}

/** Echoes cards with spaces, dashes, in quotes, and in a CSV row: each one is masked. */
function cards(body: { spaced?: string; dashed?: string; quoted?: string; csv?: string }): string {
  return `cards ${body.spaced} ${body.dashed} "${body.quoted}"\nid,pan\n7,${body.csv}`;
}

/** Echoes the order of trial 17: replay sends the masked name and address,
 * and the answer holds the masks that the capture holds (decision 221). */
function order(body: { customer_name?: string; shipping_address?: string; product_name?: string }): string {
  return `order of ${body.product_name} for ${body.customer_name} to ${body.shipping_address}`;
}

/** A request that is still in flight when a crash test kills the app. */
async function hang(): Promise<Record<string, unknown>> {
  await new Promise((resolve) => setTimeout(resolve, 60_000));
  return { ok: true };
}

// A test that starts the app with an IPC channel can ask for an exit.
// Windows has no SIGTERM that a listener sees, so this is its stop path.
// "exit" is a clean exit. "fail" exits with code 1, so the SDK keeps the
// journal and the test can read it after the app ends.
if (process.send) {
  process.on("message", (message) => {
    if (message === "exit") process.exit(0);
    if (message === "fail") process.exit(1);
  });
}

const port = Number(process.env.PORT ?? "0") || 0;
// The framework comes from argv: replay returns a mask for a secret env value.
// Only that framework loads: each replay on Windows paid about 1 ms for each
// of the 160 modules of the other one (decision 350).
if (process.argv[2] === "fastify") {
  const { default: Fastify } = await import("fastify");
  const app = Fastify();
  await app.register(reproit.fastify);
  app.get("/work", () => work());
  app.get("/boom", () => {
    throw new TypeError("fixture boom");
  });
  app.get("/check", () => {
    reproit.fail("fixture invariant");
    return { ok: true };
  });
  app.get("/pid", () => ({ pid: process.pid }));
  app.post("/hang", () => hang());
  app.post("/echo", (request) => request.body);
  app.post("/price", (request, reply) => reply.type("text/plain").send(price(request.body as object)));
  app.post("/cards", (request, reply) => reply.type("text/plain").send(cards(request.body as object)));
  app.post("/order", (request, reply) => reply.type("text/plain").send(order(request.body as object)));
  await app.listen({ port, host: "127.0.0.1" });
} else {
  const { default: express } = await import("express");
  const app = express();
  // `express-late`: the wrong order, a body parser before the middleware
  // (decision 264). Replay must still send each recorded body.
  if (process.argv[2] === "express-late") app.use(express.json());
  app.use(reproit.express());
  app.get("/work", async (_req, res) => {
    res.json(await work());
  });
  // `fixed` is a fix that reads a variable the capture never read.
  const fixed = process.argv[3] === "fixed";
  app.get("/boom", (_req, res) => {
    if (!fixed) throw new TypeError("fixture boom");
    res.json({ payments: `${process.env.PAYMENTS_URL}/charges` });
  });
  app.get("/check", (_req, res) => {
    reproit.fail("fixture invariant");
    res.json({ ok: true });
  });
  app.get("/pid", (_req, res) => {
    res.json({ pid: process.pid });
  });
  // Each status is its own failure group, which the sampler takes.
  app.get("/fail/:code", (req, res) => {
    res.sendStatus(Number(req.params.code));
  });
  // The README health route (decision 242).
  app.get("/health", (_req, res) => {
    res.json({ ok: true, capturing: reproit.capturing() });
  });
  app.use(express.json());
  app.post("/hang", async (_req, res) => {
    res.json(await hang());
  });
  app.post("/price", (req, res) => {
    res.type("text/plain").send(price(req.body as object));
  });
  app.post("/cards", (req, res) => {
    res.type("text/plain").send(cards(req.body as object));
  });
  app.post("/order", (req, res) => {
    res.type("text/plain").send(order(req.body as object));
  });
  app.listen(port, "127.0.0.1");
}
