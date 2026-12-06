// The mysql2 hook against a real MySQL 8 through the real CLI: each API
// shape records and replays as the library gives it, and a MySQL bug goes
// from `still_fails` to `fixed`, is kept, and `check` passes. The server is
// REPROIT_TEST_MYSQL_URL or a Docker container (servers.ts). The tests skip
// only when neither is there, and the seeded part is Unix only. Needs
// `npm run build:native`.
import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import { existsSync, readdirSync, rmSync, writeFileSync } from "node:fs";
import { createServer } from "node:net";
import { dirname, join } from "node:path";
import { after, before, test } from "node:test";
import { fileURLToPath } from "node:url";

import { localSink, readCapture } from "./keys.ts";
import { projectWithApp } from "./project.ts";
import { CLI_SEEDED_SKIP, serversMissing, startServer, type TestServer } from "./servers.ts";

const sdk = join(dirname(fileURLToPath(import.meta.url)), "..");
const target = process.env.CARGO_TARGET_DIR ?? join(sdk, "..", "target");
const cli = join(target, "debug", process.platform === "win32" ? "reproit.exe" : "reproit");
const SKIP = serversMissing("mysql");
let server: TestServer | undefined;
let mysqlUrl = "";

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
  server = await startServer("mysql");
  mysqlUrl = server.url;
}, { timeout: 900_000 });

after(() => server?.close());

/** Starts `fixture` in record mode in a new project, sends `requests` once
 * the app answers `ready`, and returns the project and the capture IDs. */
async function record(fixture: string, ready: string, requests: { path: string; status: number; body?: unknown }[]): Promise<{ dir: string; ids: string[] }> {
  assert.ok(existsSync(cli), `build the CLI first: ${cli}`);
  const dir = projectWithApp(["mysql2"]);
  const app = join(dir, "test", "fixtures", fixture);
  writeFileSync(join(dir, "reproit.toml"), `[app]\nstart = "node ${app.replaceAll("\\", "/")}"\n${localSink}`);
  const port = await freePort();
  const env = { ...process.env, PORT: String(port), MYSQL_URL: mysqlUrl, REPROIT_REVISION: "abcdef0", REPROIT_MODE: "record" };
  const child = spawn(process.execPath, [app], { cwd: dir, env, stdio: ["ignore", "ignore", "inherit"] });
  const base = `http://127.0.0.1:${port}`;
  try {
    for (let attempt = 0; attempt < 300; attempt += 1) {
      try {
        await fetch(`${base}${ready}`);
        break;
      } catch {
        await pause(100);
      }
    }
    for (const { path, status, body } of requests) {
      const init = body === undefined ? {} : { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify(body) };
      const response = await fetch(`${base}${path}`, init);
      assert.equal(response.status, status, `${path}: ${await response.text()}`);
    }
    const folder = join(dir, ".reproit", "captures");
    // The probe of `ready` gives a capture too.
    const want = requests.length + 1;
    let ids: string[] = [];
    for (let attempt = 0; attempt < 200 && ids.length < want; attempt += 1) {
      ids = existsSync(folder) ? readdirSync(folder).filter((f) => f.endsWith(".json")).map((f) => f.slice(0, -5)) : [];
      if (ids.length < want) await pause(50);
    }
    assert.equal(ids.length, want, `captures in ${folder}`);
    return { dir, ids };
  } finally {
    const exited = new Promise((resolve) => child.once("exit", resolve));
    if (child.exitCode === null && child.signalCode === null && child.kill()) await exited;
  }
}

function run(dir: string, ...args: string[]): { status: number | null; out: string } {
  const result = spawnSync(cli, args, { cwd: dir, encoding: "utf8" });
  return { status: result.status, out: result.stdout + result.stderr };
}

interface Effect {
  kind: string;
  call: { system?: string; sql?: string; params?: unknown[] };
  result: { ok?: { rows?: unknown; fields?: unknown }; error?: Record<string, unknown> };
}

void test("each mysql2 API shape records and replays as the library gives it", { skip: SKIP }, async () => {
  const paths = ["/promise/query", "/promise/execute", "/callback/query", "/callback/execute", "/callback/pool-connection",
    "/promise/pool-connection", "/write", "/multi", "/errors"];
  const password = "SECRET-hunter2";
  const signup = { path: "/signup", status: 200, body: { email: "ann@example.com", password } };
  const { dir, ids } = await record("mysql2.ts", "/ready", [...paths.map((path) => ({ path, status: 200 })), signup]);
  const folder = join(dir, ".reproit", "captures");
  const stored = await Promise.all(ids.map((id) => readCapture(join(folder, `${id}.json`))));
  const all = stored.join("\n");
  // The hash does not hold the password, so only the parameter name rules
  // can hide it: the column of a `?` and the key of a `SET ?` object.
  const hash = createHash("sha256").update(password).digest("hex");
  assert.ok(!all.includes(password) && !all.includes(hash), "a password hash in a parameter was stored");
  const effects = stored.flatMap((text) => {
    const capture = JSON.parse(text) as { target: { effects: Effect[] } };
    return capture.target.effects.filter((effect) => effect.kind === "database");
  });
  assert.ok(effects.length > 0 && effects.every((effect) => effect.call.system === "mysql"), all);
  const read = effects.find((effect) => effect.call.sql?.startsWith("SELECT id, name"));
  assert.deepEqual(read?.call.params, [2]);
  const duplicate = effects.find((effect) => effect.result.error?.code === "ER_DUP_ENTRY")?.result.error;
  assert.deepEqual([duplicate?.errno, duplicate?.sqlState, duplicate?.sql], [1062, "23000", true], all);
  const checked = spawnSync(cli, ["check", "--json", ...ids], { cwd: dir, encoding: "utf8" });
  const verdicts = JSON.parse(checked.stdout || "[]") as { route: string; verdict: string; detail: string }[];
  assert.ok(verdicts.length > 0, checked.stderr);
  assert.equal(verdicts.length, ids.length);
  for (const verdict of verdicts) assert.equal(verdict.verdict, "same", `${verdict.route}: ${verdict.detail}`);
});

void test("a MySQL bug replays, is fixed, kept, and checked", { skip: SKIP }, async (t) => {
  const { dir, ids } = await record("mysql2-orders.ts", "/ready", [{ path: "/orders/MUG-1", status: 500 }]);
  const failure = ids.find((id) => id.startsWith("f-"));
  assert.ok(failure, `no failure capture in ${ids.join(", ")}`);
  assert.match(run(dir, "fix", failure).out, /still_fails/);
  writeFileSync(join(dir, "fixed"), "");
  assert.match(run(dir, "fix", failure).out, /\bfixed\b/);
  const kept = run(dir, "keep", failure);
  assert.equal(kept.status, 0, kept.out);
  const checked = run(dir, "check");
  assert.equal(checked.status, 0, checked.out);
  assert.match(checked.out, /ok +fixed/, checked.out);
  // Seeded replay: the order still fails in a new MySQL before the fix, and
  // a fix that changes the query is fixed there and kept.
  await t.test("seeded replay proves a fix that changes the query", { skip: CLI_SEEDED_SKIP }, () => {
    rmSync(join(dir, "fixed"));
    assert.match(run(dir, "check", "--seeded", failure).out, /still_fails \(seeded\)/);
    writeFileSync(join(dir, "fixed-sql"), "");
    for (const args of [["check"], ["keep", failure], ["check"]]) {
      const changed = run(dir, ...args);
      assert.equal(changed.status, 0, `reproit ${args.join(" ")}: ${changed.out}`);
      if (args[0] === "check") assert.match(changed.out, /fixed \(seeded\)/, `reproit ${args.join(" ")}`);
    }
  });
});
