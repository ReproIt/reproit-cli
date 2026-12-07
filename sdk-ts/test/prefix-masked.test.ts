// Adoption trial 22 (decision 254) in Node.js: a prefix operation whose
// masked input takes another branch in replay. That operation diverges with
// or without a fix in the target, so replay ends it. A replay that gives
// `still_fails` with the same ended operations is the baseline, and the same
// replay after a change then gives `fixed`. Seeded replay proves a query fix
// with pg and with mysql2, and strict replay a code fix. Postgres and MySQL
// come from REPROIT_TEST_*_URL or Docker (servers.ts). Needs
// `npm run build:native`.
import assert from "node:assert/strict";
import { type ChildProcess, spawn, spawnSync } from "node:child_process";
import { existsSync, readdirSync, rmSync, writeFileSync } from "node:fs";
import { createServer as createHttpServer, type Server } from "node:http";
import { createServer } from "node:net";
import { dirname, join } from "node:path";
import { after, before, test } from "node:test";
import { fileURLToPath } from "node:url";

import { localSink, readCapture } from "./keys.ts";
import { killApp, projectWithApp } from "./project.ts";
import { CLI_SEEDED_SKIP, serversMissing, startServer, type TestServer } from "./servers.ts";

const here = dirname(fileURLToPath(import.meta.url));
const target = process.env.CARGO_TARGET_DIR ?? join(here, "..", "..", "target");
const cli = join(target, "debug", process.platform === "win32" ? "reproit.exe" : "reproit");
const SKIP = serversMissing("postgres", "mysql");
// Every wait has a limit.
const REQUEST_MS = 30_000;
const CLI_MS = 600_000;
const TEST_MS = 1_800_000;
const START_ATTEMPTS = 600;
const CAPTURE_ATTEMPTS = 200;

let postgres: TestServer | undefined;
let mysql: TestServer | undefined;
let hook: Server | undefined;
let hookUrl = "";

const pause = (ms: number): Promise<void> => new Promise((resolve) => setTimeout(resolve, ms));

async function freePort(): Promise<number> {
  return new Promise((resolve) => {
    const server = createServer().listen(0, "127.0.0.1", () => {
      const address = server.address();
      server.close(() => resolve(typeof address === "object" && address ? address.port : 0));
    });
  });
}

before(async () => {
  if (SKIP) return;
  postgres = await startServer("postgres");
  mysql = await startServer("mysql");
  // The webhook answers each request with 200.
  hook = createHttpServer((_req, res) => res.end("ok"));
  await new Promise<void>((resolve) => hook!.listen(0, "127.0.0.1", resolve));
  const address = hook.address();
  hookUrl = `http://127.0.0.1:${typeof address === "object" && address ? address.port : 0}/notify`;
}, { timeout: 900_000 });

after(async () => {
  hook?.closeAllConnections();
  hook?.close();
  await postgres?.close();
  await mysql?.close();
});

type Request = [method: string, path: string, body: unknown, status: number];

const customer = (name: string, email: string): object => ({ name, email, address: "1 Main Street" });
const logBug = customer("log-bug", "bob@example.com");

/** Records `requests` to the fixture with the database in `env`, and returns
 * the project and the failure capture of the last request. */
async function record(env: Record<string, string>, requests: Request[]): Promise<{ dir: string; id: string; prefix: string[] }> {
  assert.ok(existsSync(cli), `build the CLI first: ${cli}`);
  const dir = projectWithApp(["pg", "mysql2"]);
  const app = join(dir, "test", "fixtures", "customers-masked.ts");
  writeFileSync(join(dir, "reproit.toml"), `[app]\nstart = "node ${app.replaceAll("\\", "/")}"\n${localSink}`);
  writeFileSync(join(dir, "hook-url"), hookUrl);
  const port = await freePort();
  const fullEnv = { ...process.env, ...env, PORT: String(port), REPROIT_REVISION: "abcdef0", REPROIT_MODE: "record" };
  const child: ChildProcess = spawn(process.execPath, [app], { cwd: dir, env: fullEnv, stdio: ["ignore", "ignore", "inherit"] });
  const send = (path: string, init: RequestInit = {}): Promise<Response> =>
    fetch(`http://127.0.0.1:${port}${path}`, { ...init, signal: AbortSignal.timeout(REQUEST_MS) });
  try {
    for (let attempt = 0; attempt < START_ATTEMPTS && child.exitCode === null; attempt += 1) {
      try {
        await send("/ready");
        break;
      } catch {
        await pause(100);
      }
    }
    for (const [method, path, body, status] of requests) {
      const init = body === null ? { method } : { method, headers: { "content-type": "application/json" }, body: JSON.stringify(body) };
      const response = await send(path, init);
      assert.equal(response.status, status, `${method} ${path}: ${await response.text()}`);
    }
    const folder = join(dir, ".reproit", "captures");
    for (let attempt = 0; attempt < CAPTURE_ATTEMPTS; attempt += 1) {
      const files = existsSync(folder) ? readdirSync(folder).filter((f) => f.startsWith("f-") && f.endsWith(".json")) : [];
      for (const file of files) {
        const capture = JSON.parse(await readCapture(join(folder, file))) as { target: { name: string }; prefix: { name: string }[] };
        if (capture.target.name.startsWith("GET")) return { dir, id: file.slice(0, -5), prefix: capture.prefix.map((op) => op.name) };
      }
      await pause(50);
    }
    throw new Error(`no failure capture of the last request in ${folder}`);
  } finally {
    await killApp(child);
  }
}

/** Runs the CLI in `dir` and returns its whole output. */
function reproit(dir: string, ...args: string[]): string {
  const result = spawnSync(cli, args, { cwd: dir, encoding: "utf8", timeout: CLI_MS });
  if (result.error) throw new Error(`reproit ${args.join(" ")} (limit ${CLI_MS} ms): ${result.error.message}`);
  const out = result.stdout + result.stderr;
  console.log(`reproit ${args.join(" ")}: ${out.trim()}`);
  return out;
}

/** The trial shape: a query fix that only seeded replay proves. */
async function seededQueryFix(env: Record<string, string>): Promise<void> {
  const { dir, id, prefix } = await record(env, [
    ["POST", "/customers", customer("Ann Lee", "ann@example.com"), 200],
    ["POST", "/customers", logBug, 200],
    ["GET", "/customers/by-email/ann@example.com", null, 500],
  ]);
  assert.deepEqual(prefix.filter((name) => name.startsWith("POST")), ["POST /customers", "POST /customers"]);
  const fixedSql = join(dir, "fixed-sql");
  // With no baseline, the change cannot be proven.
  writeFileSync(fixedSql, "");
  let out = reproit(dir, "fix", id);
  assert.match(out, /diverged \(seeded\)/, out);
  assert.match(out, /the target gave fixed/, out);
  assert.match(out, /on the code before the fix/, out);
  rmSync(fixedSql);
  out = reproit(dir, "fix", id);
  assert.match(out, /still_fails \(seeded\)/, out);
  writeFileSync(fixedSql, "");
  out = reproit(dir, "fix", id);
  assert.match(out, /fixed \(seeded\)/, out);
  assert.match(out, /h\d+ \(POST \/customers\)/, out);
  assert.match(out, /the same replay gave still_fails before the change, so the change fixed it/, out);
  out = reproit(dir, "keep", id);
  assert.match(out, /fixed \(seeded\)/, out);
  out = reproit(dir, "check");
  assert.match(out, /ok {3}fixed \(seeded\)/, out);
}

void test("pg: a masked prefix branch does not hide a query fix", { skip: SKIP || CLI_SEEDED_SKIP, timeout: TEST_MS }, async () => {
  await seededQueryFix({ DATABASE_URL: postgres!.url });
});

void test("mysql2: a masked prefix branch does not hide a query fix", { skip: SKIP || CLI_SEEDED_SKIP, timeout: TEST_MS }, async () => {
  await seededQueryFix({ MYSQL_URL: mysql!.url });
});

void test("strict replay: a prefix op that diverges at its webhook call does not hide a code fix", { skip: SKIP, timeout: TEST_MS }, async () => {
  const { dir, id } = await record({ DATABASE_URL: postgres!.url }, [
    ["POST", "/customers", customer("Cy Doe", "cy@example.com"), 200],
    ["POST", "/pings", customer("Ann Lee", "ann@example.com"), 200],
    ["POST", "/pings", logBug, 200],
    ["GET", "/customers/latest", null, 500],
  ]);
  let out = reproit(dir, "fix", id);
  assert.match(out, /still_fails \(recorded\)/, out);
  assert.match(out, /h\d+ \(POST \/pings\)/, out);
  writeFileSync(join(dir, "fixed-code"), "");
  out = reproit(dir, "fix", id);
  assert.match(out, /fixed \(recorded\)/, out);
  assert.match(out, /h\d+ \(POST \/pings\)/, out);
  out = reproit(dir, "keep", id);
  assert.match(out, / fixed/, out);
  out = reproit(dir, "check");
  assert.match(out, /ok {3}fixed/, out);
});
