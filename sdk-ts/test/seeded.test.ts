// Seeded replay on the SDK side (decisions 93 and 94): column origins and
// spans in record mode, live database and cache calls in seeded replay, and
// operations that run at the same time. Postgres and Redis run in Docker,
// and the test skips them only when Docker is absent. The replay server is
// the engine's `ReplayServer` in a test-only binary
// (`sdk-ts/native/examples/replay_server.rs`). Needs `npm run build:native`.
import assert from "node:assert/strict";
import { type ChildProcess, spawn, spawnSync } from "node:child_process";
import { existsSync, readdirSync, readFileSync, symlinkSync, writeFileSync } from "node:fs";
import { connect, createServer, type Server } from "node:net";
import { dirname, join } from "node:path";
import { after, before, test } from "node:test";
import { fileURLToPath } from "node:url";

import { localConfig, localSink, readCapture, readJournal } from "./keys.ts";
import { projectWithApp, tempDir } from "./project.ts";

const here = dirname(fileURLToPath(import.meta.url));
const root = join(here, "..", "..");
const target = process.env.CARGO_TARGET_DIR ?? join(root, "target");
const exe = process.platform === "win32" ? ".exe" : "";
const server = join(target, "debug", "examples", `replay_server${exe}`);
const TOKEN = "seeded-test-token";

/** A call in the record format: `{kind, call}`. */
interface Call {
  kind: string;
  call: { sql?: string; command?: string };
}
type Effect = Call & { result: { ok?: Record<string, unknown> } };
interface Operation {
  id: string;
  name: string;
  effects: Effect[];
  span?: { start_us: number; end_us: number };
}
interface Capture {
  startup: Operation;
  prefix: Operation[];
  target: Operation;
}

async function freePort(): Promise<number> {
  return new Promise((resolve) => {
    const listener = createServer().listen(0, "127.0.0.1", () => {
      const address = listener.address();
      listener.close(() => resolve(typeof address === "object" && address ? address.port : 0));
    });
  });
}

const pause = (ms: number): Promise<void> => new Promise((resolve) => setTimeout(resolve, ms));

/** A directory for an app run, with the SDK's dependencies, that keeps
 * captures in the local store. */
function appDir(name: string): string {
  const dir = tempDir(`reproit-${name}-`);
  symlinkSync(join(here, "..", "node_modules"), join(dir, "node_modules"), "junction");
  writeFileSync(join(dir, "reproit.toml"), localConfig);
  return dir;
}

/** Starts a fixture in record mode and waits until `probe` answers. */
async function recordApp(dir: string, fixture: string, env: Record<string, string>, probe: string): Promise<{ child: ChildProcess; port: number }> {
  const port = await freePort();
  const fullEnv = { ...process.env, ...env, PORT: String(port), REPROIT_REVISION: "abcdef0", REPROIT_MODE: "record" };
  const child = spawn(process.execPath, [join(here, "fixtures", fixture)], { cwd: dir, env: fullEnv, stdio: "inherit" });
  for (let attempt = 0; attempt < 100; attempt += 1) {
    try {
      await fetch(`http://127.0.0.1:${port}${probe}`);
      return { child, port };
    } catch {
      await pause(100);
    }
  }
  child.kill("SIGKILL");
  throw new Error(`${fixture} did not start`);
}

/** The captures whose target has `name`, once `count` captures exist. */
async function captures(dir: string, count: number): Promise<Capture[]> {
  const folder = join(dir, ".reproit", "captures");
  for (let attempt = 0; attempt < 200; attempt += 1) {
    const files = existsSync(folder) ? readdirSync(folder).filter((f) => f.endsWith(".json")) : [];
    if (files.length >= count) return Promise.all(files.map(async (f) => JSON.parse(await readCapture(join(folder, f))) as Capture));
    await pause(50);
  }
  throw new Error(`fewer than ${count} captures in ${folder}`);
}

/** A plain copy in `dir` of the stored capture of `storeDir` that `wanted`
 * picks, for the replay server, which reads no sealed file. */
async function opened(storeDir: string, dir: string, wanted: (capture: Capture) => boolean): Promise<string> {
  const folder = join(storeDir, ".reproit", "captures");
  for (const name of readdirSync(folder)) {
    const text = await readCapture(join(folder, name));
    if (!wanted(JSON.parse(text) as Capture)) continue;
    const path = join(dir, "opened-capture.json");
    writeFileSync(path, text);
    return path;
  }
  throw new Error(`no wanted capture in ${folder}`);
}

function captureOf(all: Capture[], name: string): Capture {
  const found = all.find((capture) => capture.target.name === name);
  assert.ok(found, `no capture of ${name}: ${all.map((c) => c.target.name).join(", ")}`);
  return found;
}

function databaseResult(operation: Operation, sql: string): Record<string, unknown> {
  const effect = operation.effects.find((e) => e.kind === "database" && e.call.sql?.startsWith(sql));
  assert.ok(effect?.result.ok, `no result for ${sql}`);
  return effect.result.ok;
}

interface Replayed {
  outcomes: { id: string; status: number }[];
  seeded: { operation_id: string; seq: number; call: Call; result: Effect["result"] }[];
  divergence: string | null;
}

/** Replays a capture with the test replay server and the fixture in replay
 * mode, and returns what the server printed. */
async function replay(dir: string, fixture: string, capture: string, how: "serial" | "together", env: Record<string, string> = {}): Promise<Replayed> {
  const socket = join(dir, "replay.sock");
  const host = spawn(server, [socket, TOKEN, capture, how], { stdio: ["ignore", "pipe", "inherit"] });
  let printed = "";
  host.stdout.on("data", (chunk: Buffer) => (printed += chunk.toString()));
  for (let attempt = 0; attempt < 100 && !printed.startsWith("ready"); attempt += 1) await pause(50);
  const appEnv = { ...process.env, ...env, REPROIT_MODE: "replay", REPROIT_REPLAY_SOCKET: socket, REPROIT_REPLAY_TOKEN: TOKEN };
  const app = spawn(process.execPath, [join(here, "fixtures", fixture)], { cwd: dir, env: appEnv, stdio: "inherit" });
  const code = await new Promise<number | null>((resolve) => host.on("exit", resolve));
  app.kill("SIGKILL");
  assert.equal(code, 0, `the replay server failed: ${printed}`);
  const lines = printed.trim().split("\n").slice(1).map((line) => JSON.parse(line) as Record<string, unknown>);
  const last = lines.pop() as { seeded: Replayed["seeded"]; divergence: string | null };
  return { outcomes: lines as unknown as Replayed["outcomes"], ...last };
}

void test("operations started together run at the same time, with spans", async () => {
  assert.ok(existsSync(server), `build the test server first: cargo build -p reproit-node --example replay_server`);
  const dir = appDir("overlap");
  const { child, port } = await recordApp(dir, "overlap.ts", {}, "/nothing");
  try {
    const statuses = await Promise.all(["/left", "/right"].map(async (path) => (await fetch(`http://127.0.0.1:${port}${path}`)).status));
    assert.deepEqual(statuses, [200, 200]);
    const all = await captures(dir, 3);
    const later = all.find((capture) => capture.prefix.some((op) => op.name.startsWith("GET /left") || op.name.startsWith("GET /right")));
    assert.ok(later, "a capture holds the other request in its prefix");
    const earlier = later.prefix.at(-1) as Operation;
    assert.ok(earlier.span && later.target.span, "both operations have spans");
    assert.ok(earlier.span.start_us < later.target.span.end_us && later.target.span.start_us < earlier.span.end_us, "the spans overlap");
    assert.ok(later.startup.span && later.startup.span.start_us <= earlier.span.start_us);
  } finally {
    child.kill("SIGKILL");
  }
  // The journal of the killed process keeps the span clock too.
  const journals = join(dir, ".reproit", "journal");
  const names = readdirSync(journals).filter((f) => f.endsWith(".journal"));
  const journal = names.map((f) => readJournal(readFileSync(join(journals, f))).join("\n")).join("");
  assert.match(journal, /"t":"begin","id":"h0",.*?"at_us":\d+\}/);
  assert.match(journal, /"t":"end","id":"h0",.*?"at_us":\d+\}/);

  // One at a time, the first route waits for the second forever. Together,
  // both finish.
  const replayed = await replay(dir, "overlap.ts", await opened(dir, dir, (capture) => capture.prefix.length === 2), "together");
  // The prefix also holds the probe that waited for the app (a 404).
  assert.deepEqual(replayed.outcomes.map((o) => o.status).sort(), [200, 200, 404]);
  assert.equal(replayed.divergence, null);
});

// Seeded replay against Postgres and Redis in Docker.

const NAME = `reproit-sdk-test-${process.pid}`;
const hasDocker = spawnSync("docker", ["info"], { stdio: "ignore" }).status === 0;
const SKIP = hasDocker ? false : "Docker is absent, so the Postgres and Redis tests cannot run";
let pgPort = 0;
let redisPort = 0;
let storeDir = "";
let stored: Capture[] = [];

function docker(...args: string[]): string {
  const result = spawnSync("docker", args, { encoding: "utf8" });
  if (result.status !== 0) throw new Error(`docker ${args.join(" ")}: ${result.stderr}`);
  return result.stdout.trim();
}

function published(container: string, port: number): number {
  return Number(docker("port", container, `${port}/tcp`).split("\n")[0]?.split(":").pop());
}

async function startServices(): Promise<void> {
  docker("run", "-d", "--rm", "--name", `${NAME}-pg`, "-e", "POSTGRES_USER=reproit", "-e", "POSTGRES_DB=reproit",
    "-e", "POSTGRES_HOST_AUTH_METHOD=trust", "-p", "127.0.0.1::5432", "postgres:17-alpine");
  docker("run", "-d", "--rm", "--name", `${NAME}-redis`, "-p", "127.0.0.1::6379", "redis:7-alpine");
  pgPort = published(`${NAME}-pg`, 5432);
  redisPort = published(`${NAME}-redis`, 6379);
  // The image restarts the server after its init scripts. A TCP check
  // passes only after the final start.
  for (let attempt = 0; attempt < 120; attempt += 1) {
    if (spawnSync("docker", ["exec", `${NAME}-pg`, "pg_isready", "-h", "127.0.0.1", "-U", "reproit"]).status === 0) return;
    await pause(250);
  }
  throw new Error("Postgres did not start");
}

/** Relays a Unix socket to a TCP port, as the CLI does for the sandbox. */
function relay(path: string, port: number): { server: Server; connections: () => number } {
  let count = 0;
  const listener = createServer((socket) => {
    count += 1;
    const upstream = connect(port, "127.0.0.1");
    socket.pipe(upstream).pipe(socket);
    upstream.on("error", () => socket.destroy());
    socket.on("error", () => upstream.destroy());
  }).listen(path);
  return { server: listener, connections: () => count };
}

before(async () => {
  if (!hasDocker) return;
  await startServices();
  storeDir = appDir("store");
  const env = { DATABASE_URL: `postgres://reproit@127.0.0.1:${pgPort}/reproit`, REDIS_URL: `redis://127.0.0.1:${redisPort}` };
  const { child, port } = await recordApp(storeDir, "store.ts", env, "/count");
  try {
    for (const path of ["/todo/1", "/join", "/array"]) assert.equal((await fetch(`http://127.0.0.1:${port}${path}`)).status, 200);
    stored = await captures(storeDir, 4);
  } finally {
    child.kill();
  }
});

after(() => {
  if (!hasDocker) return;
  spawnSync("docker", ["rm", "-f", `${NAME}-pg`, `${NAME}-redis`], { stdio: "ignore" });
});

void test("pg results record the table and column of each field", { skip: SKIP }, () => {
  const count = databaseResult(captureOf(stored, "GET /count").target, "SELECT count(*)");
  assert.deepEqual(count.origins, [
    { name: "n", table: null, column: null },
    { name: "next", table: null, column: null },
  ]);
  assert.ok(Number(count.server_version_num) >= 170000, `server_version_num ${String(count.server_version_num)}`);
  const join = databaseResult(captureOf(stored, "GET /join").target, "SELECT t.title");
  assert.deepEqual(join.origins, [
    { name: "title", table: "todos", column: "title" },
    { name: "note", table: "audit.notes", column: "note" },
  ]);
  const array = databaseResult(captureOf(stored, "GET /array").target, "SELECT id, title");
  assert.deepEqual(array.rows, [[1, "write"], [2, "test"]]);
  assert.deepEqual(array.origins, [
    { name: "id", table: "todos", column: "id" },
    { name: "title", table: "todos", column: "title" },
  ]);
  // The catalog lookup is driver work, so it is not recorded.
  const all = JSON.stringify(stored);
  assert.ok(!all.includes("pg_catalog"), "the catalog query was recorded");
});

void test("seeded replay runs database and cache calls live", { skip: SKIP }, async () => {
  const capture = captureOf(stored, "GET /todo/:id");
  const dir = tempDir("reproit-seeded-");
  const postgres = relay(join(dir, ".s.PGSQL.5432"), pgPort);
  const redis = relay(join(dir, "redis.sock"), redisPort);
  try {
    const env = { REPROIT_SEEDED_POSTGRES: dir, REPROIT_SEEDED_DATABASE: "reproit", REPROIT_SEEDED_REDIS: join(dir, "redis.sock") };
    const replayed = await replay(storeDir, "store.ts", await opened(storeDir, dir, (found) => found.target.id === capture.target.id), "serial", env);
    assert.equal(replayed.divergence, null);
    assert.equal(replayed.outcomes.at(-1)?.status, 200);
    assert.ok(postgres.connections() > 0 && redis.connections() > 0, "the app used the seeded sockets");
    const target = replayed.seeded.filter((call) => call.operation_id === capture.target.id);
    const query = target.find((call) => call.call.kind === "database");
    assert.ok(query?.result.ok, "the query arrived as a seeded call");
    assert.deepEqual(query.result.ok.rows, [{ id: 1, title: "write", done: false }]);
    assert.deepEqual((query.result.ok.origins as unknown[])[0], { name: "id", table: "todos", column: "id" });
    // node-redis sets, and ioredis reads what it set.
    const cache = target.filter((call) => call.call.kind === "cache");
    assert.deepEqual(cache.map((call) => call.call.call.command), ["SET", "GET"]);
    assert.deepEqual(cache.map((call) => call.result), [{ ok: "OK" }, { ok: "node-redis" }]);
    // The migration at startup ran live too.
    assert.ok(replayed.seeded.some((call) => call.operation_id === "startup" && call.call.call.sql?.startsWith("CREATE TABLE")));
  } finally {
    postgres.server.close();
    redis.server.close();
  }
});

// The adoption trial's app cached `JSON.stringify(row)` in Redis. The capture
// stores rows as canonical JSON with sorted keys, so replay must give the row
// its recorded column order again, or the cache write differs from the
// recording and plain replay fails.
void test("replayed pg rows keep their column order", { skip: SKIP }, async () => {
  const cli = join(target, "debug", `reproit${exe}`);
  assert.ok(existsSync(cli), `build the CLI first: ${cli}`);
  const dir = projectWithApp(["pg", "redis"]);
  const app = join(dir, "test", "fixtures", "products.ts");
  writeFileSync(join(dir, "reproit.toml"), `[app]\nstart = "node ${app.replaceAll("\\", "/")}"\n${localSink}`);
  const port = await freePort();
  const env = {
    ...process.env, PORT: String(port), REPROIT_REVISION: "abcdef0", REPROIT_MODE: "record",
    DATABASE_URL: `postgres://reproit@127.0.0.1:${pgPort}/reproit`, REDIS_URL: `redis://127.0.0.1:${redisPort}`,
  };
  const child = spawn(process.execPath, [app], { cwd: dir, env, stdio: ["ignore", "ignore", "inherit"] });
  let ids: string[] = [];
  try {
    let statuses: number[] = [];
    for (let attempt = 0; attempt < 100 && statuses.length === 0; attempt += 1) {
      try {
        for (const path of ["/products/1", "/products/2"]) statuses.push((await fetch(`http://127.0.0.1:${port}${path}`)).status);
      } catch {
        statuses = [];
        await pause(100);
      }
    }
    assert.deepEqual(statuses, [200, 500]);
    await captures(dir, 2);
    ids = readdirSync(join(dir, ".reproit", "captures")).filter((f) => f.endsWith(".json")).map((f) => f.slice(0, -5));
  } finally {
    child.kill();
  }
  const result = spawnSync(cli, ["check", "--json", ...ids], { cwd: dir, encoding: "utf8" });
  const verdicts = JSON.parse(result.stdout) as { verdict: string; seeded: boolean }[];
  // Plain replay, not the seeded fallback, must give these verdicts.
  const plain = verdicts.map((v) => `${v.verdict} ${v.seeded ? "seeded" : "plain"}`).sort();
  assert.deepEqual(plain, ["same plain", "still_fails plain"], result.stdout);
});
