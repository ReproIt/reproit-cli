// Library drift (design "Adoption"): a hooked library whose shape changed is
// not patched. The SDK logs one warning, the app answers as without the SDK,
// and its captures are incomplete. The app's `pg` is a fake in the project's
// node_modules. Needs `npm run build:native`.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { existsSync, mkdirSync, readdirSync, writeFileSync } from "node:fs";
import { createServer } from "node:net";
import { join } from "node:path";
import { test } from "node:test";

import { localSink, readCapture } from "./keys.ts";
import { projectWithApp } from "./project.ts";

/** A `pg` whose Client keeps its query method under `method`. It answers the
 * SDK's catalog query as a server with no tables. */
function fakePg(method: string): string {
  return `class Client {
  async ${method}(sql) {
    if (sql.includes("server_version_num")) return { rows: [{ version: "170000", columns: [] }], fields: [] };
    return { command: "SELECT", rowCount: 1, rows: [{ id: 7, sql }], fields: [] };
  }
  async connect() {}
  async end() {}
}
module.exports = { Client, method: ${JSON.stringify(method)} };
`;
}

async function freePort(): Promise<number> {
  return new Promise((resolve) => {
    const server = createServer().listen(0, "127.0.0.1", () => {
      const address = server.address();
      server.close(() => resolve(typeof address === "object" && address ? address.port : 0));
    });
  });
}

interface Run {
  answers: string[];
  stderr: string;
  captures: Record<string, unknown>[];
}

/** Starts the fixture in `mode`, sends each path, and ends it with `/quit`. */
async function run(dir: string, mode: string): Promise<Run> {
  const port = await freePort();
  const env = { ...process.env, PORT: String(port), REPROIT_MODE: mode, REPROIT_REVISION: "abcdef0", REPROIT_JOURNAL_DIR: join(dir, "journal") };
  const child = spawn(process.execPath, [join(dir, "test", "fixtures", "drift.ts")], { cwd: dir, env, stdio: ["ignore", "ignore", "pipe"] });
  let stderr = "";
  child.stderr.on("data", (chunk: Buffer) => (stderr += chunk.toString()));
  const exited = new Promise<number | null>((resolve) => child.on("exit", resolve));
  const answers: string[] = [];
  try {
    for (let attempt = 0; answers.length === 0; attempt += 1) {
      try {
        for (const path of ["/items", "/fail"]) {
          const response = await fetch(`http://127.0.0.1:${port}${path}`);
          answers.push(`${response.status} ${await response.text()}`);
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
  const store = join(dir, ".reproit", "captures");
  const names = existsSync(store) ? readdirSync(store).filter((name) => name.endsWith(".json")) : [];
  const opened = await Promise.all(names.map((name) => readCapture(join(store, name))));
  const captures = opened.map((text) => JSON.parse(text) as Record<string, unknown>);
  return { answers, stderr, captures };
}

function project(method: string): string {
  const dir = projectWithApp();
  mkdirSync(join(dir, "node_modules", "pg"), { recursive: true });
  writeFileSync(join(dir, "node_modules", "pg", "package.json"), JSON.stringify({ name: "pg", version: "99.0.0", main: "index.js" }));
  writeFileSync(join(dir, "node_modules", "pg", "index.js"), fakePg(method));
  writeFileSync(join(dir, "reproit.toml"), `[app]\nstart = "x"\n${localSink}`);
  return dir;
}

/** The capture whose target is `route`. */
function captureOf(captures: Record<string, unknown>[], route: string): Record<string, unknown> {
  const found = captures.find((capture) => JSON.stringify(capture).includes(`"name":"${route}"`));
  assert.ok(found, `no capture of ${route} in ${captures.length}`);
  return found;
}

const WANT = ['200 [{"id":7,"sql":"SELECT id FROM items"}]', '500 {"found":1}'];

void test("a pg whose Client.prototype.query is renamed is not patched: one warning, and incomplete captures", async () => {
  const dir = project("run");
  const off = await run(dir, "off");
  assert.deepEqual(off.answers, WANT);
  const record = await run(dir, "record");
  assert.deepEqual(record.answers, off.answers, "the app answers as without the SDK");
  const warnings = record.stderr.split("\n").filter((line) => line.startsWith("reproit: warning:"));
  assert.deepEqual(warnings, ["reproit: warning: pg 99.0.0 is not hooked: it has no Client.prototype.query. Captures are incomplete."]);
  const failure = captureOf(record.captures, "GET /fail");
  assert.deepEqual(failure.replayability, { state: "incomplete", reason: "pg 99.0.0 is not hooked: it has no Client.prototype.query" });
});

void test("a pg with the expected shape is patched: no warning, and the query is recorded", async () => {
  const dir = project("query");
  const record = await run(dir, "record");
  assert.deepEqual(record.answers, WANT);
  assert.ok(!record.stderr.includes("reproit: warning:"), record.stderr);
  const failure = captureOf(record.captures, "GET /fail");
  assert.deepEqual(failure.replayability, { state: "complete" });
  assert.ok(JSON.stringify(failure).includes("SELECT id FROM items WHERE id = 0"), "the query is an effect of the capture");
});
