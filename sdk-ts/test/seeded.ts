// Seeded replay on the SDK side (decisions 93 and 94): column origins and
// spans in record mode, live database and cache calls in seeded replay, and
// operations that run at the same time. Postgres and Redis come from
// REPROIT_TEST_POSTGRES_URL and REPROIT_TEST_REDIS_URL or from Docker
// (servers.ts), and the tests skip only when neither is there. The app
// reaches them only through the replay channel (decision 338). The replay
// server is the engine's `ReplayServer` in a test-only binary
// (`sdk-ts/native/examples/replay_server.rs`). Needs `npm run build:native`.
import assert from "node:assert/strict";
import { type ChildProcess, spawn, spawnSync, type SpawnSyncReturns } from "node:child_process";
import { existsSync, readdirSync, readFileSync, symlinkSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { after, before, type TestContext } from "node:test";
import { fileURLToPath } from "node:url";

import { dockerCount } from "./docker-count.ts";
import { localConfig, localSink, readCapture, readJournal } from "./keys.ts";
import { testsInParts } from "./part.ts";
import { appPort } from "./port.ts";
import { type DirScope, killApp, projectWithApp, tempDir } from "./project.ts";
import { hasDocker, pgQuery, serversMissing, startServer, type TestServer } from "./servers.ts";
import { shellQuoted, shellWords } from "./shell.ts";

// The parts run at the same time (part.ts). Each pattern holds about as much time as
// the other parts on the Windows VM.
const test = testsInParts([/^seeded reads of rows/, /^a computed read|^a read by a key/]);

const here = dirname(fileURLToPath(import.meta.url));
const root = join(here, "..", "..");
const target = process.env.CARGO_TARGET_DIR ?? join(root, "target");
const exe = process.platform === "win32" ? ".exe" : "";
const server = join(target, "debug", "examples", `replay_server${exe}`);
const TOKEN = "seeded-test-token";
// Every wait has a limit, so a missing or silent replay server, app, CLI, or
// container fails the test with a clear error instead of hanging it.
const REQUEST_MS = 30_000;
const SERVER_READY_MS = 10_000;
const REPLAY_MS = 120_000;
const CLI_MS = 300_000;
const TEST_MS = 900_000;
// The docker calls of one seeded Postgres check on a running shared server:
// one ps for the tool, the sweep, the server, and its port, one info on local
// Linux, one psql session for all SQL scripts, and on a remote engine 2
// relays. It was 9 before decision 356, 13 before decision 355, and 14 to 15
// before decision 350.
const DOCKER_CALLS = 4;
const DOCKER_EXECS = 3;
// A copied app on Windows can take 30 s to answer. The tests try 600
// times, 100 ms apart, and TEST_MS limits each test.
const START_ATTEMPTS = 600;

/** A call in the record format: `{kind, call}`. */
interface Call {
  kind: string;
  call: { sql?: string; command?: string };
}
type Effect = Call & { result: { ok?: Record<string, unknown> }; at_us?: number };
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

const pause = (ms: number): Promise<void> => new Promise((resolve) => setTimeout(resolve, ms));

/** A request to the app that fails after REQUEST_MS. */
function request(port: number, path: string, init: RequestInit = {}): Promise<Response> {
  return fetch(`http://127.0.0.1:${port}${path}`, { ...init, signal: AbortSignal.timeout(REQUEST_MS) });
}

/** `promise`, or an error that names `what` after `ms`. */
async function within<T>(promise: Promise<T>, ms: number, what: string): Promise<T> {
  let timer: NodeJS.Timeout | undefined;
  const limit = new Promise<never>((_, reject) => {
    timer = setTimeout(() => reject(new Error(`timed out after ${ms} ms: ${what}`)), ms);
  });
  try {
    return await Promise.race([promise, limit]);
  } finally {
    clearTimeout(timer);
  }
}

/** Runs the CLI in `dir`, and fails after CLI_MS. */
function runCli(cli: string, dir: string, args: string[], env = process.env): SpawnSyncReturns<string> {
  const result = spawnSync(cli, args, { cwd: dir, encoding: "utf8", timeout: CLI_MS, env });
  if (result.error) throw new Error(`reproit ${args.join(" ")} (limit ${CLI_MS} ms): ${result.error.message}`);
  return result;
}

/** A directory for an app run, with the SDK's dependencies, that keeps
 * captures in the local store. */
function appDir(name: string, scope: DirScope = "test"): string {
  const dir = tempDir(`reproit-${name}-`, scope);
  symlinkSync(join(here, "..", "node_modules"), join(dir, "node_modules"), "junction");
  writeFileSync(join(dir, "reproit.toml"), localConfig);
  return dir;
}

/** Starts a fixture in record mode and waits until `probe` answers. */
async function recordApp(dir: string, fixture: string, env: Record<string, string>, probe: string): Promise<{ child: ChildProcess; port: number }> {
  const listen = appPort(dir);
  const fullEnv = { ...process.env, ...env, ...listen.env, REPROIT_REVISION: "abcdef0", REPROIT_MODE: "record" };
  const child = spawn(process.execPath, [join(here, "fixtures", fixture)], { cwd: dir, env: fullEnv, stdio: "inherit" });
  let port: number;
  try {
    port = await listen.port(child);
  } catch (error) {
    await killApp(child, "SIGKILL");
    throw error;
  }
  for (let attempt = 0; attempt < START_ATTEMPTS; attempt += 1) {
    try {
      await request(port, probe);
      return { child, port };
    } catch {
      await pause(100);
    }
  }
  await killApp(child, "SIGKILL");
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
  // The app stores each capture after its response, so the wanted one can
  // come after the captures that a caller waited for.
  for (let attempt = 0; attempt < 200; attempt += 1) {
    const names = existsSync(folder) ? readdirSync(folder) : [];
    for (const name of names.filter((f) => f.endsWith(".json"))) {
      const text = await readCapture(join(folder, name));
      if (!wanted(JSON.parse(text) as Capture)) continue;
      const path = join(dir, "opened-capture.json");
      writeFileSync(path, text);
      return path;
    }
    await pause(50);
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
  stalled: string | null;
  fault: string | null;
  /** Seeded streams per store (decision 338). */
  forwarded: Record<string, number>;
}

/** Replays a capture with the test replay server and the fixture in replay
 * mode, and returns what the server printed. The server forwards the seeded
 * streams of each store of `stores` to its server, as the CLI does. */
async function replay(dir: string, fixture: string, capture: string, how: "serial" | "together", env: Record<string, string> = {}, stores: Record<string, TestServer> = {}): Promise<Replayed> {
  assert.ok(existsSync(server), `build the test server first: cargo build -p reproit-node --example replay_server`);
  const socket = join(dir, "replay.sock");
  const forwards = Object.entries(stores).map(([store, to]) => `${store}=${to.host}:${to.port}`);
  const host = spawn(server, [socket, TOKEN, capture, how, ...forwards], { stdio: ["ignore", "pipe", "inherit"] });
  const exited = new Promise<number | null>((resolve) => host.on("exit", resolve));
  // A child of the server can hold its stdout open after the kill, and the
  // open pipe would keep this test process alive. The wait for the exit
  // frees the socket in `dir`, which Windows cannot delete before.
  const stop = async (): Promise<void> => {
    const killed = killApp(host, "SIGKILL");
    host.stdout.destroy();
    await killed;
  };
  let printed = "";
  let failed: Error | undefined;
  host.on("error", (error) => (failed = error));
  host.stdout.on("data", (chunk: Buffer) => (printed += chunk.toString()));
  for (let waited = 0; waited < SERVER_READY_MS && !failed && !printed.startsWith("ready"); waited += 50) await pause(50);
  if (!printed.startsWith("ready")) {
    await stop();
    throw new Error(`the replay server ${server} did not print ready within ${SERVER_READY_MS} ms: ${failed?.message ?? printed}`);
  }
  const appEnv = { ...process.env, ...env, REPROIT_MODE: "replay", REPROIT_REPLAY_SOCKET: socket, REPROIT_REPLAY_TOKEN: TOKEN };
  const app = spawn(process.execPath, [join(here, "fixtures", fixture)], { cwd: dir, env: appEnv, stdio: "inherit" });
  let code: number | null;
  try {
    code = await within(exited, REPLAY_MS, `the replay server did not finish: ${printed}`);
  } finally {
    // Windows cannot delete `dir` while a process in it lives, so the test
    // waits for each exit.
    await killApp(app, "SIGKILL");
    await stop();
  }
  assert.equal(code, 0, `the replay server failed: ${printed}`);
  const lines = printed.trim().split("\n").slice(1).map((line) => JSON.parse(line) as Record<string, unknown>);
  const last = lines.pop() as Omit<Replayed, "outcomes">;
  return { outcomes: lines as unknown as Replayed["outcomes"], ...last };
}

void test("operations started together run at the same time, with spans", { timeout: TEST_MS }, async () => {
  assert.ok(existsSync(server), `build the test server first: cargo build -p reproit-node --example replay_server`);
  const dir = appDir("overlap");
  const { child, port } = await recordApp(dir, "overlap.ts", {}, "/nothing");
  try {
    const statuses = await Promise.all(["/left", "/right"].map(async (path) => (await request(port, path)).status));
    assert.deepEqual(statuses, [200, 200]);
    const all = await captures(dir, 3);
    const later = all.find((capture) => capture.prefix.some((op) => op.name.startsWith("GET /left") || op.name.startsWith("GET /right")));
    assert.ok(later, "a capture holds the other request in its prefix");
    const earlier = later.prefix.at(-1) as Operation;
    assert.ok(earlier.span && later.target.span, "both operations have spans");
    assert.ok(earlier.span.start_us < later.target.span.end_us && later.target.span.start_us < earlier.span.end_us, "the spans overlap");
    assert.ok(later.startup.span && later.startup.span.start_us <= earlier.span.start_us);
  } finally {
    await killApp(child, "SIGKILL");
  }
  // The journal of the killed process keeps the span clock too. Windows
  // locks a live journal, so it is read after the exit.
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

// Seeded replay against Postgres and Redis: REPROIT_TEST_POSTGRES_URL and
// REPROIT_TEST_REDIS_URL, or Docker containers (servers.ts).

const SKIP = serversMissing("postgres", "redis");
let pg: TestServer | undefined;
let redis: TestServer | undefined;
let databaseUrl = "";
let redisUrl = "";
let storeDir = "";
let stored: Capture[] = [];

/** Skips `t` and returns true when the app cannot use these servers as its
 * seeded servers. The SDK connects to a seeded Postgres as `reproit` with no
 * password, and to logical database 0 of a seeded Redis with no password, as
 * the test containers take it. A shared server needs a password. */
function notSeedable(t: TestContext): boolean {
  if (!pg || !redis || (!pg.shared && !redis.shared)) return false;
  t.skip("the SDK reaches a seeded server as Postgres user reproit and Redis database 0 with no password, which these servers do not give");
  return true;
}

before(async () => {
  if (SKIP) return;
  // Containers where Docker runs, so the seeded tests run also when the
  // shared servers are set.
  const own = hasDocker();
  pg = await startServer("postgres", { own });
  redis = await startServer("redis", { own });
  databaseUrl = pg.url;
  redisUrl = redis.url;
  storeDir = appDir("store", "file");
  const env = { DATABASE_URL: databaseUrl, REDIS_URL: redisUrl };
  const { child, port } = await recordApp(storeDir, "store.ts", env, "/count");
  try {
    for (const path of ["/todo/1", "/join", "/array", "/pool"]) assert.equal((await request(port, path)).status, 200);
    stored = await captures(storeDir, 5);
  } finally {
    await killApp(child);
  }
}, { timeout: TEST_MS });

after(async () => {
  await pg?.close();
  await redis?.close();
});

void test("pg results record the table and column of each field", { skip: SKIP, timeout: TEST_MS }, () => {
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

// Decision 251: a node-redis pool makes a client when its clients are busy,
// which depends on other requests, and a new client draws random bytes for
// its ID. Making a client is driver work, so replay matches.
void test("a client that a redis pool makes is not the app's random draw", { skip: SKIP, timeout: TEST_MS }, async () => {
  const capture = captureOf(stored, "GET /pool");
  const kinds = capture.target.effects.map((e) => e.kind);
  assert.equal(kinds.filter((kind) => kind === "cache").length, 2);
  assert.ok(!kinds.includes("random"), kinds.join(" "));
  const dir = tempDir("reproit-pool-");
  symlinkSync(join(here, "..", "node_modules"), join(dir, "node_modules"), "junction");
  const env = { DATABASE_URL: databaseUrl, REDIS_URL: redisUrl };
  const replayed = await replay(dir, "store.ts", await opened(storeDir, dir, (found) => found.target.id === capture.target.id), "serial", env);
  assert.equal(replayed.divergence, null);
  assert.equal(replayed.outcomes.at(-1)?.status, 200);
});

// Decision 338: the app gets the names of the stores and no address, and
// reaches them only through seeded streams of the replay channel.
void test("seeded replay runs database and cache calls live", { skip: SKIP, timeout: TEST_MS }, async (t) => {
  assert.ok(pg && redis, "the servers did not start");
  if (notSeedable(t)) return;
  const capture = captureOf(stored, "GET /todo/:id");
  const dir = tempDir("reproit-seeded-");
  const env = { REPROIT_SEEDED_STORES: "postgres,redis", REPROIT_SEEDED_DATABASE: pg.scope };
  const replayed = await replay(storeDir, "store.ts", await opened(storeDir, dir, (found) => found.target.id === capture.target.id), "serial", env, { postgres: pg, redis });
  assert.equal(replayed.divergence, null);
  assert.equal(replayed.outcomes.at(-1)?.status, 200);
  assert.equal(replayed.fault, null);
  assert.ok((replayed.forwarded.postgres ?? 0) > 0 && (replayed.forwarded.redis ?? 0) > 0, "the app used the channel");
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
});

// The adoption trial's app cached `JSON.stringify(row)` in Redis. The capture
// stores rows as canonical JSON with sorted keys, so replay must give the row
// its recorded column order again, or the cache write differs from the
// recording and plain replay fails.
void test("replayed pg rows keep their column order", { skip: SKIP, timeout: TEST_MS }, async () => {
  const cli = join(target, "debug", `reproit${exe}`);
  assert.ok(existsSync(cli), `build the CLI first: ${cli}`);
  const dir = projectWithApp(["pg", "redis"]);
  const app = join(dir, "test", "fixtures", "products.ts");
  writeFileSync(join(dir, "reproit.toml"), `[app]\nstart = "node ${app.replaceAll("\\", "/")}"\n${localSink}`);
  const listen = appPort(dir);
  const env = {
    ...process.env, ...listen.env, REPROIT_REVISION: "abcdef0", REPROIT_MODE: "record",
    DATABASE_URL: databaseUrl, REDIS_URL: redisUrl,
  };
  const child = spawn(process.execPath, [app], { cwd: dir, env, stdio: ["ignore", "ignore", "inherit"] });
  let ids: string[] = [];
  try {
    const port = await listen.port(child);
    let statuses: number[] = [];
    for (let attempt = 0; attempt < START_ATTEMPTS && statuses.length === 0; attempt += 1) {
      try {
        for (const path of ["/products/1", "/products/2"]) statuses.push((await request(port, path)).status);
      } catch {
        statuses = [];
        await pause(100);
      }
    }
    assert.deepEqual(statuses, [200, 500]);
    await captures(dir, 2);
    ids = readdirSync(join(dir, ".reproit", "captures")).filter((f) => f.endsWith(".json")).map((f) => f.slice(0, -5));
  } finally {
    await killApp(child);
  }
  const result = runCli(cli, dir, ["check", "--json", ...ids]);
  const verdicts = JSON.parse(result.stdout) as { verdict: string; seeded: boolean }[];
  // Plain replay, not the seeded fallback, must give these verdicts.
  const plain = verdicts.map((v) => `${v.verdict} ${v.seeded ? "seeded" : "plain"}`).sort();
  assert.deepEqual(plain, ["same plain", "still_fails plain"], result.stdout);
});

// Regression (trial 9): each seeded turn waited on a thread of the libuv
// pool, which has four, and the wait for the next operation holds one. Three
// waiting operations took the rest, so the operation they waited for could
// not ask for its turn, and each wait stalled. Here the six operations run
// at the same time, and the recorded order is the reverse of the start
// order, so the first five wait for one that starts later.
void test("seeded turns do not use up the libuv pool", { skip: SKIP, timeout: TEST_MS }, async (t) => {
  const dir = appDir("turns");
  const env = { REDIS_URL: redisUrl };
  const { child, port } = await recordApp(dir, "turns.ts", env, "/nothing");
  const names = ["a", "b", "c", "d", "e", "f"];
  let path: string;
  try {
    for (const name of names) assert.equal((await request(port, `/${name}`)).status, 200);
    // The app stores each capture after its response, so the wait for the
    // last one ends before the app does.
    path = await opened(dir, dir, (capture) => capture.target.name === "GET /f");
  } finally {
    await killApp(child);
  }
  const capture = JSON.parse(readFileSync(path, "utf8")) as Capture;
  const routes = [...capture.prefix, capture.target].filter((op) => op.name.startsWith("GET /") && op.name !== "GET /nothing");
  assert.deepEqual(routes.map((op) => op.name), names.map((name) => `GET /${name}`));
  routes.forEach((op, index) => {
    op.span = { start_us: 1_000 + index, end_us: 100_000 };
    for (const effect of op.effects) if (effect.kind === "cache") effect.at_us = 50_000 - index;
  });
  writeFileSync(path, JSON.stringify(capture));
  await t.test("the seeded replay runs the turns in the recorded order", async (sub) => {
    assert.ok(pg && redis, "the servers did not start");
    if (notSeedable(sub)) return;
    const seededEnv = { REPROIT_SEEDED_STORES: "postgres,redis", REPROIT_SEEDED_DATABASE: pg.scope };
    const replayed = await replay(dir, "turns.ts", path, "together", seededEnv, { postgres: pg, redis });
    assert.equal(replayed.divergence, null);
    assert.equal(replayed.stalled, null, "a turn waited for the full limit");
    const order = replayed.seeded.filter((call) => call.call.kind === "cache" && call.operation_id !== "startup");
    const expected = [...routes].reverse().map((op) => op.id);
    assert.deepEqual(order.map((call) => call.operation_id), expected);
  });
});

// Trial 9: on the code that recorded a race, `check --seeded` must give
// `still_fails`. The trial app diverged in run 1, so it could not. On a
// loaded host the replies came out of the database order, and the race did
// not occur in any of the 20 runs until the runs learned the order
// (decision 178).
void test("seeded replay of a recorded race still fails", { skip: SKIP, timeout: TEST_MS }, async (t) => {
  const cli = join(target, "debug", `reproit${exe}`);
  assert.ok(existsSync(cli), `build the CLI first: ${cli}`);
  const dir = projectWithApp(["pg", "redis"]);
  const app = join(dir, "test", "fixtures", "race.ts");
  writeFileSync(join(dir, "reproit.toml"), `[app]\nstart = "node ${app.replaceAll("\\", "/")}"\n${localSink}`);
  const listen = appPort(dir);
  const env = {
    ...process.env, ...listen.env, REPROIT_REVISION: "abcdef0", REPROIT_MODE: "record",
    DATABASE_URL: databaseUrl, REDIS_URL: redisUrl,
  };
  const child = spawn(process.execPath, [app], { cwd: dir, env, stdio: ["ignore", "ignore", "inherit"] });
  let failure = "";
  try {
    const port = await listen.port(child);
    for (let attempt = 0; attempt < START_ATTEMPTS; attempt += 1) {
      try {
        await request(port, "/ready");
        break;
      } catch {
        await pause(100);
      }
    }
    const order = async (): Promise<number> => {
      const body = JSON.stringify({ id: 1, qty: 1 });
      const headers = { "content-type": "application/json" };
      return (await request(port, "/orders", { method: "POST", headers, body })).status;
    };
    const statuses = await Promise.all(Array.from({ length: 8 }, order));
    // On a loaded host, an order can read the stock after three others took
    // it and answer 409. The fixture makes four orders take it.
    assert.ok(statuses.every((status) => status === 201 || status === 409), `statuses ${statuses.join(",")}`);
    const folder = join(dir, ".reproit", "captures");
    for (let attempt = 0; attempt < 200 && !failure; attempt += 1) {
      const files = existsSync(folder) ? readdirSync(folder) : [];
      failure = files.find((f) => f.startsWith("f-") && f.endsWith(".json"))?.slice(0, -5) ?? "";
      if (!failure) await pause(50);
    }
    assert.ok(failure, `the race made a failure capture (statuses ${statuses.join(",")})`);
  } finally {
    await killApp(child);
  }
  await t.test("the seeded check gives still_fails", () => {
    const result = runCli(cli, dir, ["check", "--seeded", "--json", failure]);
    const [verdict] = JSON.parse(result.stdout) as { verdict: string; seeded: boolean; detail: string }[];
    assert.equal(verdict?.verdict, "still_fails", result.stdout + result.stderr);
    assert.equal(verdict.seeded, true);
  });
});

// Adoption trial 11: with a `$.name` rule, the name of a pg row was masked,
// but the same row cached as JSON text in Redis kept `"name":"Mug"` in clear.
// Replay gave the app the masked row, so its cache write differed from the
// recording, and `check` gave `incomplete (seeded)` on the code that
// recorded the failure. The rule now masks the value inside JSON text too,
// with the bytes that `JSON.stringify` of the masked row gives.
void test("a field rule masks a value inside cached JSON text, and replay stays exact", { skip: SKIP, timeout: TEST_MS }, async (t) => {
  const cli = join(target, "debug", `reproit${exe}`);
  assert.ok(existsSync(cli), `build the CLI first: ${cli}`);
  const dir = projectWithApp(["pg", "redis"]);
  const app = join(dir, "test", "fixtures", "cached.ts");
  const config = `[app]\nstart = "node ${app.replaceAll("\\", "/")}"\n[redact]\nfields = ["$.name"]\n${localSink}`;
  writeFileSync(join(dir, "reproit.toml"), config);
  const listen = appPort(dir);
  const env = {
    ...process.env, ...listen.env, REPROIT_REVISION: "abcdef0", REPROIT_MODE: "record",
    DATABASE_URL: databaseUrl, REDIS_URL: redisUrl,
  };
  const child = spawn(process.execPath, [app], { cwd: dir, env, stdio: ["ignore", "ignore", "inherit"] });
  const folder = join(dir, ".reproit", "captures");
  let failure = "";
  try {
    const port = await listen.port(child);
    let statuses: number[] = [];
    for (let attempt = 0; attempt < START_ATTEMPTS && statuses.length === 0; attempt += 1) {
      try {
        for (const path of ["/mugs/1", "/mugs/1/label"]) statuses.push((await request(port, path)).status);
      } catch {
        statuses = [];
        await pause(100);
      }
    }
    assert.deepEqual(statuses, [200, 500]);
    for (let attempt = 0; attempt < 200 && !failure; attempt += 1) {
      const files = existsSync(folder) ? readdirSync(folder) : [];
      failure = files.find((f) => f.startsWith("f-") && f.endsWith(".json"))?.slice(0, -5) ?? "";
      if (!failure) await pause(50);
    }
    assert.ok(failure, "the label request made a failure capture");
  } finally {
    await killApp(child);
  }
  // The name is never in clear: not in the row, the cache write, or the read.
  const text = await readCapture(join(folder, `${failure}.json`));
  assert.ok(!/\bMug\b/.test(text), "the capture holds the name in clear");
  const capture = JSON.parse(text) as Capture;
  type CacheEffect = Effect & { call: { command?: string; args?: string[] } };
  const all = [...capture.prefix, capture.target].flatMap((op) => op.effects) as CacheEffect[];
  const set = all.find((e) => e.kind === "cache" && e.call.command === "SET");
  const written = set?.call.args?.[1] ?? "";
  assert.match(written, /^\{"id":1,"name":"redacted-[0-9a-f]{32}","price_cents":1200,"stock":null\}$/);
  const read = all.find((e) => e.kind === "cache" && e.call.command === "GET" && typeof e.result.ok === "string");
  assert.equal(read?.result.ok, written, "the cached read holds the same mask as the write");

  const check = (...args: string[]): string => {
    const result = runCli(cli, dir, ["check", "--json", ...args, failure]);
    const [verdict] = JSON.parse(result.stdout || "[]") as { verdict: string; seeded: boolean }[];
    assert.ok(verdict, result.stdout + result.stderr);
    return `${verdict.verdict} ${verdict.seeded ? "seeded" : "plain"}`;
  };
  assert.equal(check(), "still_fails plain");
  await t.test("the seeded check gives still_fails before the fix", () => {
    assert.equal(check("--seeded"), "still_fails seeded");
  });
  writeFileSync(join(dir, "fixed"), "");
  assert.equal(check(), "fixed plain");
  await t.test("the seeded check gives fixed after the fix", () => {
    assert.equal(check("--seeded"), "fixed seeded");
  });
});

// Adoption trial 12 (Fastify and pg): the app reads the price by the primary
// key and does not select the key, `SELECT price_cents FROM catalog WHERE
// sku = $1`. Seeded replay could not seed the row that the read returned,
// so every seeded check of the capture was `incomplete`, before and after
// the fix. The key now comes from the parameter that `sku = $1` binds. The
// fix adds an outbound call, which takes an answer, and changes the INSERT,
// which moves replay to seeded mode.
void test("a read by a key that it does not select is seeded, and the fix is proven", { skip: SKIP, timeout: TEST_MS }, async (t) => {
  const cli = join(target, "debug", `reproit${exe}`);
  assert.ok(existsSync(cli), `build the CLI first: ${cli}`);
  const dir = projectWithApp(["pg"]);
  const app = join(dir, "test", "fixtures", "pricing.ts");
  writeFileSync(join(dir, "reproit.toml"), `[app]\nstart = "node ${app.replaceAll("\\", "/")}"\n${localSink}`);
  const listen = appPort(dir);
  const env = {
    ...process.env, ...listen.env, REPROIT_REVISION: "abcdef0", REPROIT_MODE: "record",
    DATABASE_URL: databaseUrl,
  };
  const child = spawn(process.execPath, [app], { cwd: dir, env, stdio: ["ignore", "ignore", "inherit"] });
  const folder = join(dir, ".reproit", "captures");
  let failure = "";
  try {
    const port = await listen.port(child);
    for (let attempt = 0; attempt < START_ATTEMPTS; attempt += 1) {
      try {
        await request(port, "/ready");
        break;
      } catch {
        await pause(100);
      }
    }
    // The row comes from outside the app, as in production.
    await pgQuery(databaseUrl, "INSERT INTO catalog VALUES ('MUG-1', 'Mug', 1200) ON CONFLICT DO NOTHING");
    const body = JSON.stringify({ sku: "MUG-1", qty: 2 });
    const headers = { "content-type": "application/json" };
    const status = (await request(port, "/orders", { method: "POST", headers, body })).status;
    assert.equal(status, 500);
    for (let attempt = 0; attempt < 200 && !failure; attempt += 1) {
      const files = existsSync(folder) ? readdirSync(folder) : [];
      failure = files.find((f) => f.startsWith("f-") && f.endsWith(".json"))?.slice(0, -5) ?? "";
      if (!failure) await pause(50);
    }
    assert.ok(failure, "the order made a failure capture");
  } finally {
    await killApp(child);
  }
  const run = (...args: string[]): { status: number | null; out: string } => {
    const result = runCli(cli, dir, args);
    return { status: result.status, out: result.stdout + result.stderr };
  };
  await t.test("the seeded check fails before the fix and proves the fix with an answer", () => {
    // Before the fix, the seeded check fails again with the recorded error.
    const before = run("check", "--seeded", failure);
    assert.match(before.out, /still_fails \(seeded\)/, before.out);
    writeFileSync(join(dir, "fixed"), "");
    // The fix makes an outbound call that the capture does not hold.
    const stopped = runCli(cli, dir, ["check", "--json", failure]);
    const shown = stopped.stdout + stopped.stderr;
    type Stopped = { verdict: string; stopped_at?: { kind: string; call_key: string } };
    const [verdict] = JSON.parse(stopped.stdout || "[]") as Stopped[];
    assert.equal(verdict?.verdict, "diverged", shown);
    assert.ok(verdict.stopped_at?.kind === "http", shown);
    const answer = join(dir, "rate.json");
    const rate = { ok: { status: 200, headers: [], body: { encoding: "json", value: { basis_points: 800 } } } };
    writeFileSync(answer, JSON.stringify(rate));
    const ported = run("keep", failure, "--answer", verdict.stopped_at.call_key, answer);
    assert.equal(ported.status, 0, ported.out);
    const fixed = /fixed \(seeded, 1 answered call: GET (http:\/\/)?tax\.test\/rate/;
    assert.match(ported.out, fixed);
    const kept = run("check");
    assert.equal(kept.status, 0, kept.out);
    assert.match(kept.out, fixed);
  });
});

// Adoption trial 13 (Fastify and pg): a long-running process served an
// unrelated request before the failing order. Its id parsed to null, so the
// app read `WHERE id = $1` with null. Seeded replay said `incomplete`,
// because no seeded row had that key, although `id = NULL` matches no row.
// So the fix could not be proven from the real capture (decision 186).
void test("a prefix read by a null key does not make seeded replay incomplete", { skip: SKIP, timeout: TEST_MS }, async (t) => {
  const cli = join(target, "debug", `reproit${exe}`);
  assert.ok(existsSync(cli), `build the CLI first: ${cli}`);
  const dir = projectWithApp(["pg"]);
  const app = join(dir, "test", "fixtures", "members.ts");
  writeFileSync(join(dir, "reproit.toml"), `[app]\nstart = "node ${app.replaceAll("\\", "/")}"\n${localSink}`);
  const listen = appPort(dir);
  const env = {
    ...process.env, ...listen.env, REPROIT_REVISION: "abcdef0", REPROIT_MODE: "record",
    DATABASE_URL: databaseUrl,
  };
  const child = spawn(process.execPath, [app], { cwd: dir, env, stdio: ["ignore", "ignore", "inherit"] });
  const folder = join(dir, ".reproit", "captures");
  let failure = "";
  try {
    const port = await listen.port(child);
    for (let attempt = 0; attempt < START_ATTEMPTS; attempt += 1) {
      try {
        await request(port, "/ready");
        break;
      } catch {
        await pause(100);
      }
    }
    // The member comes from outside the app, as in production.
    await pgQuery(databaseUrl, "INSERT INTO members VALUES (1, 'Ann') ON CONFLICT DO NOTHING");
    assert.equal((await request(port, "/members/does-not-matter")).status, 404);
    const body = JSON.stringify({ member_id: 1, cents: 1200, currency: "SEK" });
    const headers = { "content-type": "application/json" };
    assert.equal((await request(port, "/orders", { method: "POST", headers, body })).status, 500);
    for (let attempt = 0; attempt < 200 && !failure; attempt += 1) {
      const files = existsSync(folder) ? readdirSync(folder) : [];
      failure = files.find((f) => f.startsWith("f-") && f.endsWith(".json"))?.slice(0, -5) ?? "";
      if (!failure) await pause(50);
    }
    assert.ok(failure, "the order made a failure capture");
  } finally {
    await killApp(child);
  }
  // The capture holds the unrelated request and its read by a null key.
  const capture = JSON.parse(await readCapture(join(folder, `${failure}.json`))) as Capture;
  type Read = Effect & { call: { params?: unknown[] } };
  const reads = capture.prefix.flatMap((op) => op.effects) as Read[];
  const byNull = reads.find((e) => e.call.sql?.startsWith("SELECT id, name FROM members") && e.call.params?.[0] === null);
  assert.ok(byNull, "the prefix holds the read by a null key");
  const run = (...args: string[]): { status: number | null; out: string } => {
    const result = runCli(cli, dir, args);
    return { status: result.status, out: result.stdout + result.stderr };
  };
  await t.test("the seeded check fails before the fix and proves the fix", () => {
    const before = run("check", "--seeded", failure);
    assert.match(before.out, /still_fails \(seeded\)/, before.out);
    writeFileSync(join(dir, "fixed"), "");
    const after = run("check", failure);
    assert.equal(after.status, 0, after.out);
    assert.match(after.out, /ok {3}fixed \(seeded\)/, after.out);
  });
});

// Decision 325: a masked `uuid` key and a masked `date` keep their types in
// the seeded database, and the app's masked parameter reaches it as its
// stand-in, so a `$1::uuid` cast takes it. Before, the seed made the key
// `text`, and the cast refused the mask: `different_failure`.
void test("a masked uuid key passes a parameter cast in seeded replay", { skip: SKIP, timeout: TEST_MS }, async (t) => {
  const cli = join(target, "debug", `reproit${exe}`);
  assert.ok(existsSync(cli), `build the CLI first: ${cli}`);
  const dir = projectWithApp(["pg"]);
  const app = join(dir, "test", "fixtures", "resets.ts");
  writeFileSync(join(dir, "reproit.toml"), `[app]\nstart = "node ${app.replaceAll("\\", "/")}"\n${localSink}`);
  const listen = appPort(dir);
  const env = { ...process.env, ...listen.env, REPROIT_REVISION: "abcdef0", REPROIT_MODE: "record", DATABASE_URL: databaseUrl };
  const child = spawn(process.execPath, [app], { cwd: dir, env, stdio: ["ignore", "ignore", "inherit"] });
  const folder = join(dir, ".reproit", "captures");
  const token = "6f1c2a9e-4b7d-4c3e-9a2f-0d8e7b6a5c41";
  let failure = "";
  try {
    const port = await listen.port(child);
    for (let attempt = 0; attempt < START_ATTEMPTS; attempt += 1) {
      try {
        await request(port, "/ready");
        break;
      } catch {
        await pause(100);
      }
    }
    // The reset comes from outside the app, as in production.
    await pgQuery(databaseUrl, "INSERT INTO resets VALUES ($1, 'ann@example.com', '1990-05-01') ON CONFLICT DO NOTHING", [token]);
    const headers = { "content-type": "application/json" };
    const status = (await request(port, "/reset", { method: "POST", headers, body: JSON.stringify({ token }) })).status;
    assert.equal(status, 500);
    for (let attempt = 0; attempt < 200 && !failure; attempt += 1) {
      const files = existsSync(folder) ? readdirSync(folder) : [];
      failure = files.find((f) => f.startsWith("f-") && f.endsWith(".json"))?.slice(0, -5) ?? "";
      if (!failure) await pause(50);
    }
    assert.ok(failure, "the reset made a failure capture");
  } finally {
    await killApp(child);
  }
  const text = await readCapture(join(folder, `${failure}.json`));
  assert.ok(!text.includes(token) && !text.includes("1990-05-01"), "the capture holds the token or the date");
  const run = (...args: string[]): string => {
    const result = runCli(cli, dir, args);
    return result.stdout + result.stderr;
  };
  await t.test("the seeded check fails as recorded, then proves the fix", () => {
    const before = run("check", "--seeded", failure);
    assert.match(before, /still_fails \(seeded\)/, before);
    writeFileSync(join(dir, "fixed"), "");
    const after = run("check", "--seeded", failure);
    assert.match(after, /fixed \(seeded\)/, after);
  });
});

// Adoption trial 27 (Fastify and pg, decision 293). A fix changes a read
// after an insert from the id to the email. With a UNIQUE email the read
// reads at most the row that the capture made, so the fix is `fixed
// (seeded)`. With a plain email the read can find rows that the capture
// never saw: it stops, writes the row that it found as an answer file, and
// prints the command that uses it.
void test("a read by a unique column is proven, and a read by another column takes the rows it found", { skip: SKIP, timeout: TEST_MS }, async (t) => {
  const cli = join(target, "debug", `reproit${exe}`);
  assert.ok(existsSync(cli), `build the CLI first: ${cli}`);
  const dir = projectWithApp(["pg"]);
  const app = join(dir, "test", "fixtures", "signup-pg.ts");
  writeFileSync(join(dir, "reproit.toml"), `[app]\nstart = "node ${app.replaceAll("\\", "/")}"\n${localSink}`);
  const listen = appPort(dir);
  const env = {
    ...process.env, ...listen.env, REPROIT_REVISION: "abcdef0", REPROIT_MODE: "record",
    DATABASE_URL: databaseUrl,
  };
  const child = spawn(process.execPath, [app], { cwd: dir, env, stdio: ["ignore", "ignore", "inherit"] });
  const folder = join(dir, ".reproit", "captures");
  const failures = new Map<string, string>();
  try {
    const port = await listen.port(child);
    for (let attempt = 0; attempt < START_ATTEMPTS; attempt += 1) {
      try {
        await request(port, "/ready");
        break;
      } catch {
        await pause(100);
      }
    }
    const headers = { "content-type": "application/json" };
    // The unique signup first, so it is in the prefix of the plain one.
    for (const kind of ["unique", "plain"]) {
      const body = JSON.stringify({ name: "Ann Lee", email: `ann.${kind}@example.com` });
      assert.equal((await request(port, `/signup/${kind}`, { method: "POST", headers, body })).status, 500);
    }
    for (let attempt = 0; attempt < 200 && failures.size < 2; attempt += 1) {
      const files = existsSync(folder) ? readdirSync(folder).filter((f) => f.startsWith("f-") && f.endsWith(".json")) : [];
      for (const file of files) {
        const capture = JSON.parse(await readCapture(join(folder, file))) as Capture & { target: { input?: { path?: string } } };
        const kind = JSON.stringify(capture.target.input).includes("/signup/unique") ? "unique" : "plain";
        failures.set(kind, file.slice(0, -5));
      }
      if (failures.size < 2) await pause(50);
    }
    assert.equal(failures.size, 2, "each signup made a failure capture");
  } finally {
    await killApp(child);
  }
  const run = (...args: string[]): { status: number | null; out: string } => {
    const result = runCli(cli, dir, args);
    return { status: result.status, out: result.stdout + result.stderr };
  };
  await t.test("the unique read is fixed, and the plain read is fixed with the answer that it found", () => {
    const unique = failures.get("unique") ?? "";
    const plain = failures.get("plain") ?? "";
    for (const id of [unique, plain]) assert.match(run(id).out, /still_fails/);
    writeFileSync(join(dir, "fixed"), "");
    const proven = run(unique);
    assert.match(proven.out, /fixed \(seeded\)/, proven.out);
    assert.ok(!proven.out.includes("answered"), proven.out);
    type Stopped = { verdict: string; stopped_at?: { call_key: string; command: string | null; answer: string } };
    const stopped = JSON.parse(runCli(cli, dir, ["--json", plain]).stdout || "{}") as Stopped;
    assert.equal(stopped.verdict, "incomplete", JSON.stringify(stopped));
    const stop = stopped.stopped_at;
    const file = join(dir, ".reproit", "answers", plain, `${(stop?.call_key ?? "").replace(":", "-")}.json`);
    assert.ok(stop?.command, JSON.stringify(stopped));
    assert.ok(stop.command.endsWith(` --answer ${stop.call_key} ${shellQuoted(file)}`), stop.command);
    assert.match(stop.answer, /holds 1 row of signup_plain: the row that the capture saw and that matches this read\. Production may have had more/);
    const answer = JSON.parse(readFileSync(file, "utf8")) as { ok: { rows: { email: string }[] } };
    assert.equal(answer.ok.rows.length, 1, JSON.stringify(answer));
    assert.match(answer.ok.rows[0]?.email ?? "", /^redacted-[0-9a-f]+@redacted\.invalid$/);
    const printed = run(plain);
    assert.ok(printed.out.includes(`answer it: ${stop.command}`), printed.out);
    const fixed = run(...shellWords(stop.command).slice(1));
    assert.match(fixed.out, /fixed \(seeded, 1 answered call/, fixed.out);
    const kept = run("keep", plain, "--answer", stop.call_key, file);
    assert.equal(kept.status, 0, kept.out);
    const checked = run("check", plain);
    assert.equal(checked.status, 0, checked.out);
    assert.match(checked.out, /fixed \(seeded, 1 answered call/, checked.out);
  });
});

// Adoption trial 34 (decision 304). Another session inserts a customer
// between two creates, so a seeded replay of the second create gets another
// ID, and its read by that ID reads a row that the replay made. A lookup of
// customer 999 found no row after the first create, so the fixed legacy
// lookup of 999 is proven with no answer. The fixed email search finds no
// row in the seeded database, and its answer file says that no row matches.
// Kept as it is, or with the row that production had, each search is fixed.
void test("seeded reads of rows that the capture never read are proven or answered", { skip: SKIP, timeout: TEST_MS }, async (t) => {
  const cli = join(target, "debug", `reproit${exe}`);
  assert.ok(existsSync(cli), `build the CLI first: ${cli}`);
  const dir = projectWithApp(["pg"]);
  const app = join(dir, "test", "fixtures", "customers-gaps-pg.ts");
  writeFileSync(join(dir, "reproit.toml"), `[app]\nstart = "node ${app.replaceAll("\\", "/")}"\n${localSink}`);
  const listen = appPort(dir);
  const env = { ...process.env, ...listen.env, REPROIT_REVISION: "abcdef0", REPROIT_MODE: "record", DATABASE_URL: databaseUrl };
  const child = spawn(process.execPath, [app], { cwd: dir, env, stdio: ["ignore", "ignore", "inherit"] });
  const folder = join(dir, ".reproit", "captures");
  type Found = Capture & { id: string; captured_at_ms: number; target: { name: string } };
  let failures: Found[] = [];
  try {
    const port = await listen.port(child);
    for (let attempt = 0; attempt < START_ATTEMPTS; attempt += 1) {
      try {
        await request(port, "/ready");
        break;
      } catch {
        await pause(100);
      }
    }
    const gets: [string, number][] = [
      ["/customers/new?email=ann2%40example.com", 200], ["/customers/999", 404],
      ["/customers/new?email=bo%40example.com", 200], ["/legacy/customers/999", 500],
      ["/customers/search/dee%40example.com", 500], ["/customers/find/eve%40example.com", 500],
    ];
    for (const [at, [path, status]] of gets.entries()) {
      if (at === 1) await pgQuery(databaseUrl, "INSERT INTO gap_customers (name, email, address) VALUES ('Dee', 'dee@example.com', '2 Side St')");
      assert.equal((await request(port, path)).status, status, path);
    }
    for (let attempt = 0; attempt < 200 && failures.length < 3; attempt += 1) {
      const files = existsSync(folder) ? readdirSync(folder).filter((f) => f.startsWith("f-") && f.endsWith(".json")) : [];
      failures = await Promise.all(files.map(async (file) => JSON.parse(await readCapture(join(folder, file))) as Found));
      if (failures.length < 3) await pause(50);
    }
    assert.equal(failures.length, 3, "each failing request made a failure capture");
  } finally {
    await killApp(child);
  }
  const run = (...args: string[]): { status: number | null; out: string } => {
    const result = runCli(cli, dir, args);
    return { status: result.status, out: result.stdout + result.stderr };
  };
  failures.sort((a, b) => a.captured_at_ms - b.captured_at_ms);
  const [legacy, dee, eve] = failures.map((f) => f.id);
  await t.test("the legacy lookup, the filled search, and the empty search are fixed and kept", () => {
    assert.match(run(legacy ?? "").out, /still_fails/);
    writeFileSync(join(dir, "fixed-legacy"), "");
    const proven = run(legacy ?? "");
    assert.match(proven.out, /fixed \(seeded\)/, proven.out);
    assert.ok(!proven.out.includes("answered"), proven.out);
    // One seeded check on a running shared server makes a bounded number of
    // docker calls, on each route (decision 350). Each call costs about 150 ms
    // on a remote engine.
    const count = dockerCount(dir);
    if (count) {
      const counted = runCli(cli, dir, [legacy ?? ""], count.env);
      assert.match(counted.stdout + counted.stderr, /fixed \(seeded\)/, counted.stderr);
      // The sweep of ended runs removes their containers by ID. Other test
      // files end runs at any time, so those calls are not the check's own.
      const calls = count.calls().filter(([kind, , , id]) => !(kind === "rm" && /^[0-9a-f]{12,64}$/.test(id ?? "")));
      const kinds = calls.map(([kind]) => kind ?? "");
      const shown = calls.map((call) => call.slice(0, 3).join(" ")).join("\n");
      assert.ok(calls.length <= DOCKER_CALLS, `${calls.length} docker calls:\n${shown}`);
      assert.ok(kinds.filter((kind) => kind === "exec").length <= DOCKER_EXECS, shown);
    }
    assert.equal(run("keep", legacy ?? "").status, 0);
    // A fix proves nothing until replay of the code with the bug fails.
    for (const id of [dee, eve]) assert.match(run(id ?? "").out, /still_fails/);
    writeFileSync(join(dir, "fixed-search"), "");
    // The fixed search of Dee is in the prefix of Eve's capture, so that
    // capture stops at it first. Production had Dee, so each answer of a
    // search for her holds her row, and the find of Eve stays empty.
    const deeRow = { id: 3, name: "Dee", address: "2 Side St" };
    for (const [id, stops] of [[dee, 1], [eve, 2]] as const) {
      type Stopped = { verdict: string; stopped_at?: { call_key: string; operation: string; answer: string } };
      const answers: string[] = [];
      for (let at = 0; at < stops; at += 1) {
        const stopped = JSON.parse(runCli(cli, dir, ["--json", id ?? "", ...answers]).stdout || "{}") as Stopped;
        assert.equal(stopped.verdict, "incomplete", JSON.stringify(stopped));
        const stop = stopped.stopped_at;
        assert.match(stop?.answer ?? "", /this file says no row of gap_customers matches\. If production had one, add it here/);
        const key = stop?.call_key ?? "";
        const file = join(dir, ".reproit", "answers", id ?? "", `${key.replace(":", "-")}.json`);
        const answer = JSON.parse(readFileSync(file, "utf8")) as { ok: { rows: unknown[]; example: { email: string } } };
        assert.deepEqual(answer.ok.rows, []);
        assert.match(answer.ok.example.email, /^redacted-[0-9a-f]+@redacted\.invalid$/);
        if (stop?.operation.includes("/customers/search/")) {
          answer.ok.rows = [{ ...deeRow, email: answer.ok.example.email }];
          writeFileSync(file, JSON.stringify(answer));
        }
        answers.push("--answer", key, file);
      }
      const fixed = run(id ?? "", ...answers);
      assert.match(fixed.out, new RegExp(`fixed \\(seeded, ${stops} answered call`), fixed.out);
      const kept = run("keep", id ?? "", ...answers);
      assert.equal(kept.status, 0, kept.out);
    }
    const checked = run("check");
    assert.equal(checked.status, 0, checked.out);
  });
});

// Adoption trial 42 (decision 314). The fix of a count over rows that the
// capture never read cannot be proven by seeding: the capture holds only the
// count. Seeded replay stops at the read, prints the answer command, and
// takes the result rows of the read, checked against its columns.
void test("a computed read over rows that the capture never read takes its result rows", { skip: SKIP, timeout: TEST_MS }, async (t) => {
  const cli = join(target, "debug", `reproit${exe}`);
  assert.ok(existsSync(cli), `build the CLI first: ${cli}`);
  const dir = projectWithApp(["pg"]);
  const app = join(dir, "test", "fixtures", "summary-pg.ts");
  writeFileSync(join(dir, "reproit.toml"), `[app]\nstart = "node ${app.replaceAll("\\", "/")}"\n${localSink}`);
  const listen = appPort(dir);
  const env = { ...process.env, ...listen.env, REPROIT_REVISION: "abcdef0", REPROIT_MODE: "record", DATABASE_URL: databaseUrl };
  const child = spawn(process.execPath, [app], { cwd: dir, env, stdio: ["ignore", "ignore", "inherit"] });
  const folder = join(dir, ".reproit", "captures");
  let id = "";
  try {
    const port = await listen.port(child);
    for (let attempt = 0; attempt < START_ATTEMPTS && (await request(port, "/ready").then(() => false, () => true)); attempt += 1) await pause(100);
    assert.equal((await request(port, "/customers/1/summary")).status, 500);
    for (let attempt = 0; attempt < 200 && !id; attempt += 1) {
      const files = existsSync(folder) ? readdirSync(folder).filter((f) => f.startsWith("f-") && f.endsWith(".json")) : [];
      id = files[0]?.slice(0, -5) ?? "";
      if (!id) await pause(50);
    }
    assert.ok(id, "the failing summary made a failure capture");
  } finally {
    await killApp(child);
  }
  const run = (...args: string[]): { status: number | null; out: string } => {
    const result = runCli(cli, dir, args);
    return { status: result.status, out: result.stdout + result.stderr };
  };
  await t.test("the fix stops at the count, takes the answered count, and is kept", () => {
    assert.match(run(id).out, /still_fails/);
    writeFileSync(join(dir, "fixed-summary"), "");
    const printed = run(id);
    type Stopped = { verdict: string; stopped_at?: { call_key: string; command: string | null; answer: string } };
    const stopped = JSON.parse(runCli(cli, dir, ["--json", id]).stdout || "{}") as Stopped;
    assert.equal(stopped.verdict, "incomplete", JSON.stringify(stopped));
    const stop = stopped.stopped_at;
    assert.ok(stop?.command, printed.out);
    assert.ok(printed.out.includes(`answer it: ${stop.command}`), printed.out);
    assert.match(stop.answer, /\{"ok": \{"rows": \[\{"customer_count": <number>\}\]\}\}/, stop.answer);
    const file = join(dir, "count.json");
    const answer = (rows: unknown): string[] => {
      writeFileSync(file, JSON.stringify({ ok: { rows } }));
      return ["--answer", stop.call_key, file];
    };
    for (const [rows, refusal] of [[[{ count: 1 }], /no column count/], [[{ customer_count: "1" }], /holds a number/]] as const) {
      const refused = run(id, ...answer(rows));
      assert.notEqual(refused.status, 0, refused.out);
      assert.match(refused.out, refusal, refused.out);
    }
    const args = answer([{ customer_count: 1 }]);
    // Every call now has a recording or an answer, so strict replay proves it.
    const answered = /fixed \((seeded, )?1 answered call: database SELECT count/;
    const fixed = run(id, ...args);
    assert.match(fixed.out, answered, fixed.out);
    const kept = run("keep", id, ...args);
    assert.equal(kept.status, 0, kept.out);
    const checked = run("check", id);
    assert.equal(checked.status, 0, checked.out);
    assert.match(checked.out, answered, checked.out);
  });
});
