// A body parser before `reproit.express()` on a server that the SDK does not
// watch: the capture has no request body, so the SDK warns once and marks the
// capture incomplete (decision 264). The roundtrip test covers the same order
// on a server that `listen` starts, where the body is recorded. Needs `npm
// run build:native`.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { existsSync, readdirSync, writeFileSync } from "node:fs";
import { createServer } from "node:net";
import { join } from "node:path";
import { test } from "node:test";

import { localSink, readCapture } from "./keys.ts";
import { projectWithApp } from "./project.ts";

async function freePort(): Promise<number> {
  return new Promise((resolve) => {
    const server = createServer().listen(0, "127.0.0.1", () => {
      const address = server.address();
      server.close(() => resolve(typeof address === "object" && address ? address.port : 0));
    });
  });
}

void test("a body read before the middleware is a warning and an incomplete capture", async () => {
  const dir = projectWithApp();
  writeFileSync(join(dir, "reproit.toml"), `[app]\nstart = "x"\n${localSink}`);
  const port = await freePort();
  const env = { ...process.env, PORT: String(port), REPROIT_MODE: "record", REPROIT_REVISION: "abcdef0", REPROIT_JOURNAL_DIR: join(dir, "journal") };
  const child = spawn(process.execPath, [join(dir, "test", "fixtures", "unwatched.ts")], { cwd: dir, env, stdio: ["ignore", "ignore", "pipe"] });
  let stderr = "";
  child.stderr.on("data", (chunk: Buffer) => (stderr += chunk.toString()));
  const exited = new Promise<number | null>((resolve) => child.on("exit", resolve));
  const statuses: number[] = [];
  try {
    for (let attempt = 0; statuses.length === 0; attempt += 1) {
      try {
        for (const name of ["first", "second"]) {
          const body = JSON.stringify({ name });
          const headers = { "content-type": "application/json" };
          statuses.push((await fetch(`http://127.0.0.1:${port}/fail`, { method: "POST", headers, body })).status);
        }
      } catch (error) {
        if (attempt > 200 || child.exitCode !== null) throw error;
        await new Promise((resolve) => setTimeout(resolve, 100));
      }
    }
    await fetch(`http://127.0.0.1:${port}/quit`);
    assert.equal(await exited, 0, stderr);
  } finally {
    child.kill();
  }
  assert.deepEqual(statuses, [500, 500]);
  const warnings = stderr.split("\n").filter((line) => line.startsWith("reproit: warning:"));
  const reason = "a body parser read the request body before app.use(reproit.express()), so the capture has no request body";
  assert.deepEqual(warnings, [`reproit: warning: ${reason}. Put it before express.json() and the other body parsers.`]);
  const store = join(dir, ".reproit", "captures");
  const names = existsSync(store) ? readdirSync(store).filter((name) => name.endsWith(".json")) : [];
  const opened = await Promise.all(names.map((name) => readCapture(join(store, name))));
  const captures = opened.map((text) => JSON.parse(text) as { target: { name: string }; replayability: unknown });
  const of = (route: string): unknown => captures.find((capture) => capture.target.name === route)?.replayability;
  assert.deepEqual(of("POST /fail"), { state: "incomplete", reason }, stderr);
  // A request with no body is not marked.
  assert.deepEqual(of("GET /quit"), { state: "complete" }, stderr);
});
