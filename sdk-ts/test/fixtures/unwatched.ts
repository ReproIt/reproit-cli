// The app of body-order.test.ts: a body parser before the middleware, on an
// HTTP server that `listen` never starts. A socket handoff gives it each
// connection, so the SDK cannot watch the request bodies (decision 264).
import "../../src/register.ts";
import { native } from "../../src/engine.ts";
import * as reproit from "../../src/index.ts";
import express from "express";
import { renameSync, writeFileSync } from "node:fs";
import http from "node:http";
import net from "node:net";

const app = express();
app.use(express.json());
app.use(reproit.express());
app.post("/fail", (req, res) => {
  res.status(500).json(req.body);
});
app.get("/quit", (_req, res) => {
  // The exit waits for the uploads, as the drain on SIGTERM does. On exit the
  // SDK spools a capture that is still queued, so a slow machine found no
  // capture of this request in the sink after a fixed wait alone.
  const exit = (): void => process.exit(0);
  res.on("finish", () => setTimeout(() => void native.drain().then(exit, exit), 500));
  res.json({ ok: true });
});
const server = http.createServer(app);
// The first `listen` of an HTTP server ends startup.
const ender = http.createServer().listen(0, "127.0.0.1", () => ender.close());
const handoff = net.createServer((socket) => server.emit("connection", socket));
handoff.listen(Number(process.env.PORT), "127.0.0.1", () => {
  // The test reads the port from this file. A rename is atomic.
  const file = process.env.REPROIT_TEST_PORT_FILE;
  const address = handoff.address();
  if (!file || address === null || typeof address !== "object") return;
  writeFileSync(`${file}.tmp`, String(address.port));
  renameSync(`${file}.tmp`, file);
});
