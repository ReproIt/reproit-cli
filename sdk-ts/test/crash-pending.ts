// Trial 20 in Node.js (decisions 240 and 241). A request waits for a query
// on a locked table, and the process is killed. The next start makes a
// crash capture in which the query is pending, not missing. `reproit <id>` gives
// `still_fails` for the app that still waits, and `fixed` for the fix that
// adds pg's `query_timeout`. `keep` and `check` pass. Trial 21 (decision
// 255): the same with Fastify and pino, where a log line reads the clock
// after each response, also from a sealed crash object. The email in the path
// and in the query parameter is in no journal record, no capture, and no
// output of `bugs`, `reproit <id>`, `keep`, or `check`. Also: a next start that
// cannot open the old journal key makes a sealed crash object that replays
// the same, a statement that waits for a pool client is pending, the client
// timeouts of fetch, http.request, and mysql2 end a pending call in replay.
// Decision 253: seeded replay holds a pending MySQL query on a table lock,
// a Redis BLPOP on the empty seeded list, a Redis GET on a paused Redis, and
// a MongoDB insert on a collection lock, so the unchanged app still fails
// and a timeout fixes it.
// Decision 266 (trial 26): a crash target whose recording ends before the
// crash, from a cut journal and from memory pressure. The unchanged app ends
// at the end of the recording as the crash, also when the capture holds no
// MongoDB call for seeded replay, and `keep` keeps it.
// Postgres, MySQL, and Redis are REPROIT_TEST_<KIND>_URL or Docker containers
// (servers.ts). Needs `npm run build:native`.
import assert from "node:assert/strict";
import { type ChildProcess, spawn, spawnSync } from "node:child_process";
import { randomBytes } from "node:crypto";
import { existsSync, mkdirSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { createServer as createHttpServer } from "node:http";
import { connect, createServer, type Socket } from "node:net";
import { dirname, join } from "node:path";
import { after, before } from "node:test";
import { fileURLToPath } from "node:url";

import { Redis } from "ioredis";
import mysql from "mysql2/promise.js";
import pg from "pg";

import { journalRecords, localSink, readCapture, readJournal } from "./keys.ts";
import { testsInParts } from "./part.ts";
import { appPort } from "./port.ts";
import { killApp, projectWithApp } from "./project.ts";
import { pgQuery, serversMissing, startServer, type TestServer } from "./servers.ts";

// The parts run at the same time (part.ts). Each pattern holds about as much time as
// the other parts on the Windows VM.
const test = testsInParts([/^trial 38:/, /^trial 31:/, /^a mysql2 query pending|^a MongoDB insert/]);

const sdk = join(dirname(fileURLToPath(import.meta.url)), "..");
const target = process.env.CARGO_TARGET_DIR ?? join(sdk, "..", "target");
const cli = join(target, "debug", process.platform === "win32" ? "reproit.exe" : "reproit");
const PG_SKIP = serversMissing("postgres");
const MYSQL_SKIP = serversMissing("mysql");
const REDIS_SKIP = serversMissing("redis");
/** Seeded replay of MongoDB starts its own server, which needs Docker. */
const MONGO_SKIP = serversMissing("mongodb");
/** The address trial 20 found in clear, at a reserved test domain. */
const EMAIL = "capture.20@example.invalid";
const FORMS = [EMAIL, encodeURIComponent(EMAIL)];
// Every wait has a limit, so a silent app, server, or CLI fails the test.
const WAIT_MS = 30_000;
const CLI_MS = 300_000;
const TEST_MS = 900_000;
/** A call waits this long before the kill, beyond the 1 s timeout of each fix. */
const WAITED_MS = 1_500;
const journalKey = process.env.REPROIT_JOURNAL_KEY ?? "";

let postgres: TestServer | undefined;
let mysqlServer: TestServer | undefined;
let redisServer: TestServer | undefined;

before(async () => {
  const startPg = async (): Promise<void> => {
    if (PG_SKIP) return;
    postgres = await startServer("postgres");
    await pgQuery(postgres.url, "CREATE TABLE customers (id int8 PRIMARY KEY, email text NOT NULL)");
    await pgQuery(postgres.url, "INSERT INTO customers VALUES (1, $1)", [EMAIL]);
  };
  const startMysql = async (): Promise<void> => {
    if (MYSQL_SKIP) return;
    mysqlServer = await startServer("mysql");
    await withMysql(async (connection) => {
      await connection.query("CREATE TABLE customers (id int PRIMARY KEY, email varchar(100) NOT NULL)");
      await connection.query("INSERT INTO customers VALUES (1, ?)", [EMAIL]);
    });
  };
  const startRedis = async (): Promise<void> => {
    if (!REDIS_SKIP) redisServer = await startServer("redis");
  };
  await Promise.all([startPg(), startMysql(), startRedis()]);
}, { timeout: 900_000 });

after(async () => {
  await Promise.all([postgres?.close(), mysqlServer?.close(), redisServer?.close()]);
});

const pause = (ms: number): Promise<void> => new Promise((resolve) => setTimeout(resolve, ms));

async function until<T>(what: string, found: () => Promise<T | undefined>): Promise<T> {
  const deadline = Date.now() + WAIT_MS;
  while (Date.now() < deadline) {
    const value = await found();
    if (value !== undefined) return value;
    await pause(100);
  }
  throw new Error(`timed out after ${WAIT_MS} ms: ${what}`);
}

async function withMysql<T>(use: (connection: mysql.Connection) => Promise<T>): Promise<T> {
  const connection = await mysql.createConnection({ uri: mysqlServer?.url ?? "", connectTimeout: WAIT_MS });
  try {
    return await use(connection);
  } finally {
    await connection.end();
  }
}

function assertNoEmail(text: string, where: string): void {
  for (const form of FORMS) assert.ok(!text.includes(form), `${where} holds the email: ${text}`);
}

/** A project with `fixture`, whose captures stay in the local store. */
function project(fixture: string, packages: string[]): string {
  assert.ok(existsSync(cli), `build the CLI first: ${cli}`);
  const dir = projectWithApp(packages, "linked");
  const app = join(dir, "test", "fixtures", fixture);
  writeFileSync(join(dir, "reproit.toml"), `[app]\nstart = "node ${app.replaceAll("\\", "/")}"\n${localSink}`);
  return dir;
}

interface App {
  dir: string;
  fixture: string;
  env: Record<string, string>;
}

/** Starts the fixture in record mode and waits until it serves. */
async function startApp(app: App, key: string): Promise<{ child: ChildProcess; port: number }> {
  const listen = appPort(app.dir);
  const env = { ...process.env, ...app.env, ...listen.env, REPROIT_REVISION: "abcdef0", REPROIT_MODE: "record", REPROIT_JOURNAL_KEY: key };
  const path = join(app.dir, "test", "fixtures", app.fixture);
  const child = spawn(process.execPath, [path], { cwd: app.dir, env, stdio: ["ignore", "ignore", "inherit"] });
  let port = 0;
  const ready = async (): Promise<true | undefined> =>
    (await fetch(`http://127.0.0.1:${port}/ready`, { signal: AbortSignal.timeout(WAIT_MS) }).catch(() => null))?.ok ? true : undefined;
  try {
    port = await listen.port(child);
    await until("the app serves", ready);
  } catch (error) {
    await killApp(child, "SIGKILL");
    throw error;
  }
  return { child, port };
}

/** A request that waits: the abort in `finally` of the caller ends it. */
function send(port: number, path: string, requests: AbortController): void {
  fetch(`http://127.0.0.1:${port}${path}`, { signal: requests.signal }).catch(() => undefined);
}

/** Records a crash: `waiting` sends the requests and returns when their
 * calls wait. After `WAITED_MS` more the app is killed, `release` ends the
 * wait, and a next start with `nextKey` makes the crash captures. Returns
 * the text of each journal record of the killed process. */
async function recordCrash(app: App, waiting: (port: number, requests: AbortController) => Promise<void>, release: () => Promise<void>, nextKey = journalKey): Promise<string[]> {
  const requests = new AbortController();
  let child: ChildProcess | undefined;
  let port = 0;
  try {
    try {
      ({ child, port } = await startApp(app, journalKey));
      await waiting(port, requests);
      await pause(WAITED_MS);
      await killApp(child, "SIGKILL");
    } finally {
      await release();
    }
    const journals = join(app.dir, ".reproit", "journal");
    const name = readdirSync(journals).find((file) => file.endsWith(".journal"));
    assert.ok(name, "no journal");
    const records = readJournal(readFileSync(join(journals, name)));
    assertNoEmail(records.join("\n"), "a journal record");
    ({ child, port } = await startApp(app, nextKey));
    // The next start writes its crash captures, or its sealed crash objects.
    const folder = join(app.dir, ".reproit", "captures");
    const crashed = async (): Promise<true | undefined> => {
      const files = existsSync(folder) ? readdirSync(folder).filter((f) => f.endsWith(".json")) : [];
      const texts = await Promise.all(files.map((file) => readCapture(join(folder, file))));
      return texts.some((text) => text.startsWith('{"sealed_crash":') || "crash" in (JSON.parse(text) as object)) ? true : undefined;
    };
    await until("the crash captures", crashed);
    return records;
  } finally {
    requests.abort();
    if (child) await killApp(child, "SIGKILL");
  }
}

interface Effect {
  kind: string;
  call: { sql?: string; url?: string; command?: string };
  end: string;
  waited_ms?: number;
}
interface Capture {
  id: string;
  crash?: unknown;
  replayability: unknown;
  prefix: { name: string; effects: Effect[] }[];
  target: { name: string; effects: Effect[] };
}

/** The stored crash captures, each with its JSON text. A sealed crash object
 * is not a capture: only the CLI opens it. */
async function crashCaptures(dir: string): Promise<{ capture: Capture; text: string }[]> {
  const folder = join(dir, ".reproit", "captures");
  const files = existsSync(folder) ? readdirSync(folder).filter((f) => f.endsWith(".json")) : [];
  const texts = await Promise.all(files.map((file) => readCapture(join(folder, file))));
  return texts.filter((text) => !text.startsWith('{"sealed_crash":'))
    .map((text) => ({ capture: JSON.parse(text) as Capture, text }))
    .filter(({ capture }) => capture.crash);
}

/** The one crash capture whose target name starts with `name`, checked to be
 * complete, to hold no email, and to have `pending` calls that waited. */
async function pendingCapture(dir: string, name: string, pending: (effect: Effect) => boolean): Promise<Capture> {
  const found = (await crashCaptures(dir)).filter(({ capture }) => capture.target.name.startsWith(name));
  assert.equal(found.length, 1, `crash captures of ${name}: ${found.map(({ capture }) => capture.target.name).join(", ")}`);
  const { capture, text } = found[0]!;
  assertNoEmail(text, "the crash capture");
  assert.ok(!JSON.stringify(capture.replayability).includes("incomplete"), JSON.stringify(capture.replayability));
  const waited = capture.target.effects.filter(pending);
  assert.ok(waited.length > 0 && waited.every((effect) => (effect.waited_ms ?? 0) >= 1_000), JSON.stringify(capture.target.effects));
  return capture;
}

/** Runs the CLI in `dir`, and checks that no output of it holds the email. */
function reproit(dir: string, ...args: string[]): { status: number | null; stdout: string; out: string } {
  const result = spawnSync(cli, args, { cwd: dir, encoding: "utf8", timeout: CLI_MS });
  if (result.error) throw new Error(`reproit ${args.join(" ")} (limit ${CLI_MS} ms): ${result.error.message}`);
  const out = result.stdout + result.stderr;
  assertNoEmail(out, `reproit ${args.join(" ")}`);
  return { status: result.status, stdout: result.stdout, out };
}

interface Verdict {
  verdict: string;
  detail: string;
  seeded: boolean;
}

/** The verdict of `reproit <id> --json`. */
function fixVerdict(dir: string, id: string): Verdict {
  const fixed = reproit(dir, id, "--no-sandbox", "--json");
  const found = JSON.parse(fixed.stdout || "{}") as Partial<Verdict>;
  assert.ok(found.verdict, `no verdict: ${fixed.out}`);
  return { verdict: found.verdict, detail: found.detail ?? "", seeded: found.seeded === true };
}

/** The verdict of `check --seeded --json`: seeded replay of the app as it is. */
function seededVerdict(dir: string, id: string): Verdict {
  const checked = reproit(dir, "check", "--seeded", id, "--no-sandbox", "--json");
  const [found] = JSON.parse(checked.stdout || "[]") as Partial<Verdict>[];
  assert.ok(found?.verdict, `no verdict: ${checked.out}`);
  return { verdict: found.verdict, detail: found.detail ?? "", seeded: found.seeded === true };
}

/** Seeded replay holds the pending call, so the unchanged app waits until
 * the recorded crash (decision 253). */
function assertSeededStillWaits(dir: string, id: string): void {
  const { verdict, detail, seeded } = seededVerdict(dir, id);
  assert.deepEqual([verdict, seeded], ["still_fails", true], detail);
  assert.match(detail, /still waited for a call with no end/);
}

/** `reproit <id>` gives `fixed (seeded)`, then `keep` and `check` pass. */
function assertFixedSeededAndKept(dir: string, id: string): void {
  const { verdict, detail, seeded } = fixVerdict(dir, id);
  assert.deepEqual([verdict, seeded], ["fixed", true], detail);
  const kept = reproit(dir, "keep", id, "--no-sandbox");
  assert.equal(kept.status, 0, kept.out);
  const checked = reproit(dir, "check", "--no-sandbox");
  assert.equal(checked.status, 0, checked.out);
}

/** A server that takes each connection and never answers, as a database
 * that hangs does. */
async function silentServer(): Promise<{ port: number; close: () => Promise<void> }> {
  const sockets = new Set<Socket>();
  const server = createServer((socket) => {
    sockets.add(socket);
    socket.on("error", () => undefined);
  });
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  const address = server.address();
  const port = typeof address === "object" && address ? address.port : 0;
  const close = async (): Promise<void> => {
    for (const socket of sockets) socket.destroy();
    await new Promise((resolve) => server.close(resolve));
  };
  return { port, close };
}

/** Replay waited for the pending call until the recorded crash. */
function assertStillWaits(dir: string, id: string): void {
  const { verdict, detail } = fixVerdict(dir, id);
  assert.equal(verdict, "still_fails", detail);
  assert.match(detail, /still waited for a call with no end/);
}

/** The fix in a file named `fixed` gives `fixed`. */
function assertFixed(dir: string, id: string): void {
  writeFileSync(join(dir, "fixed"), "");
  const { verdict, detail } = fixVerdict(dir, id);
  assert.equal(verdict, "fixed", detail);
}

/** The whole fix: the crash replays, the fix fixes it, and `keep` and
 * `check` pass. A divergence in the prefix leaves `still_fails` standing, so
 * only `fixed` shows that the prefix replays. */
function assertFixKeepCheck(dir: string, id: string): void {
  assertStillWaits(dir, id);
  reproit(dir, id, "--no-sandbox");
  assertFixed(dir, id);
  reproit(dir, id, "--no-sandbox");
  const kept = reproit(dir, "keep", id, "--no-sandbox");
  assert.equal(kept.status, 0, kept.out);
  for (const args of [["check", "--no-sandbox"], ["check", "--no-sandbox", "--json"]]) {
    const checked = reproit(dir, ...args);
    assert.equal(checked.status, 0, checked.out);
  }
}

/** Trial 21: GET /ready read the clock only for the log line after its
 * response, and the crash capture keeps that read (decision 255). */
function assertLateClock(capture: Capture): void {
  const ready = capture.prefix.find((op) => op.name === "GET /ready");
  assert.ok(ready?.effects.some((effect) => effect.kind === "clock"), JSON.stringify(capture.prefix));
}

const BY_EMAIL = "SELECT id FROM customers WHERE email";

/** An exclusive lock on the customers table of Postgres. `waits` returns
 * when a statement that starts with `waiter` waits for it. */
async function pgLock(waiter = BY_EMAIL): Promise<{ waits: () => Promise<void>; release: () => Promise<void> }> {
  const lock = new pg.Client({ connectionString: postgres?.url, connectionTimeoutMillis: WAIT_MS, query_timeout: WAIT_MS });
  await lock.connect();
  await lock.query("BEGIN; LOCK TABLE customers IN ACCESS EXCLUSIVE MODE");
  const sql = `SELECT count(*)::int AS n FROM pg_stat_activity WHERE wait_event_type = 'Lock' AND query LIKE '${waiter}%'`;
  // Another client: a transaction sees one snapshot of pg_stat_activity.
  const waiting = async (): Promise<true | undefined> => ((await pgQuery(postgres?.url ?? "", sql))[0]?.n ? true : undefined);
  return {
    waits: async () => void (await until("the query waits for the lock", waiting)),
    release: async () => {
      try {
        await lock.query("ROLLBACK");
      } finally {
        await lock.end();
      }
    },
  };
}

/** Express (trial 20) and Fastify (trial 21), both with pino. */
const PG_FIXTURES = ["customers.ts", "customers-fastify.ts"];

function pgApp(fixture = "customers.ts"): App {
  return { dir: project(fixture, ["pg", "pino"]), fixture, env: { DATABASE_URL: postgres?.url ?? "" } };
}

/** Records the crash of GET /customers/by-email/:email on a locked table. */
async function pgCrash(app: App, nextKey = journalKey): Promise<string[]> {
  const lock = await pgLock();
  const waiting = async (port: number, requests: AbortController): Promise<void> => {
    send(port, `/customers/by-email/${EMAIL}`, requests);
    await lock.waits();
  };
  return recordCrash(app, waiting, lock.release, nextKey);
}

const isQuery = (sql: string) => (effect: Effect): boolean => effect.call.sql?.startsWith(sql) ?? false;

for (const fixture of PG_FIXTURES) {
  void test(`${fixture}: a query pending at a kill replays as the crash, and a query timeout fixes it`, { skip: PG_SKIP, timeout: TEST_MS }, async () => {
    const app = pgApp(fixture);
    const records = await pgCrash(app);
    assert.ok(records.some((json) => json.includes('"t":"pending"') && json.includes(BY_EMAIL)), records.join("\n"));
    // The request never ended, so Express never named its route: the name is the masked path.
    const capture = await pendingCapture(app.dir, "GET /customers/by-email/", isQuery(BY_EMAIL));
    assertLateClock(capture);
    for (const args of [["bugs", "--captures"], ["bugs", "--captures", "--json"]]) {
      const listed = reproit(app.dir, ...args);
      assert.equal(listed.status, 0, listed.out);
      assert.ok(listed.out.includes(capture.id), listed.out);
    }
    assertFixKeepCheck(app.dir, capture.id);
  });

  void test(`${fixture}: a sealed crash object keeps the pending query`, { skip: PG_SKIP, timeout: TEST_MS }, async () => {
    const app = pgApp(fixture);
    // A next start with a new journal key cannot open the old journal, so it
    // stores a sealed crash object that only the CLI opens (decision 176).
    await pgCrash(app, randomBytes(32).toString("hex"));
    const folder = join(app.dir, ".reproit", "captures");
    let id: string | undefined;
    for (const file of readdirSync(folder).filter((f) => f.endsWith(".json"))) {
      if ((await readCapture(join(folder, file))).startsWith('{"sealed_crash":')) id = file.slice(0, -5);
    }
    assert.ok(id, "no sealed crash object");
    const listed = reproit(app.dir, "bugs", "--captures", "--json");
    assert.ok(listed.out.includes(id), listed.out);
    assertFixKeepCheck(app.dir, id);
  });
}

const INSERT = "INSERT INTO customers (id, email)";

// Trial 31 (decision 303): the INSERT of a transaction waits for a lock and
// the process is killed. Each fix asks Postgres to end the wait: the pool
// config sets `statement_timeout`, which strict replay sees, or the
// transaction sets `lock_timeout`, a new statement that seeded replay runs.
for (const fix of ["statement-timeout", "lock-timeout"]) {
  void test(`trial 31: an insert that waits at a kill ends at the ${fix} of a fix, and keep holds the 502`, { skip: PG_SKIP, timeout: TEST_MS }, async () => {
    const app = { dir: project("insert-fastify.ts", ["pg"]), fixture: "insert-fastify.ts", env: { DATABASE_URL: postgres?.url ?? "" } };
    // The lock comes after the startup, which creates the table as trial 31 did.
    let lock: Awaited<ReturnType<typeof pgLock>> | undefined;
    const waiting = async (port: number, requests: AbortController): Promise<void> => {
      lock = await pgLock(INSERT);
      const body = JSON.stringify({ id: 31, email: EMAIL });
      const init = { method: "POST", headers: { "content-type": "application/json" }, body, signal: requests.signal };
      fetch(`http://127.0.0.1:${port}/customers`, init).catch(() => undefined);
      await lock.waits();
      // A wait of some seconds makes the count of keep replays show in its time.
      await pause(4_000);
    };
    await recordCrash(app, waiting, async () => lock?.release());
    const capture = await pendingCapture(app.dir, "POST /customers", isQuery(INSERT));
    const id = capture.id;
    writeFileSync(join(app.dir, fix), "");
    const ended = fixVerdict(app.dir, id);
    assert.equal(ended.verdict, "different_failure", ended.detail);
    rmSync(join(app.dir, fix));
    const unchanged = reproit(app.dir, id, "--no-sandbox");
    assert.match(unchanged.out, /still_fails \(recorded\)( \(unsandboxed\))?: replay reached the crash/);
    assert.ok(unchanged.out.includes(`a fix bounds this wait (a timeout on the call or on the database server). Then keep it: reproit keep ${id} --no-sandbox --expect <status>`), unchanged.out);
    // Keep of the unchanged app replays at most three times, each the length
    // of the recorded wait plus 1 s (trial 31: keep ran past 40 s).
    const waitedMs = Math.max(...capture.target.effects.map((effect) => effect.waited_ms ?? 0));
    const started = Date.now();
    const failing = reproit(app.dir, "keep", id, "--expect", "502", "--no-sandbox");
    const keptMs = Date.now() - started;
    console.log(`keep --expect 502 of the unchanged app: ${keptMs} ms, recorded wait ${waitedMs} ms`);
    assert.equal(failing.status, 0, failing.out);
    assert.ok(keptMs < 3 * (waitedMs + 1_000) + 3_000, `keep took ${keptMs} ms for a wait of ${waitedMs} ms: ${failing.out}`);
    const before = reproit(app.dir, "check", "--no-sandbox");
    assert.ok(before.status !== 0 && before.out.includes("still_fails"), before.out);
    writeFileSync(join(app.dir, fix), "");
    // The kept check states 502, so the fix that gives it is `fixed`.
    const fixed = fixVerdict(app.dir, id);
    assert.equal(fixed.verdict, "fixed", fixed.detail);
    assert.match(fixed.detail, /status 502/);
    const kept = reproit(app.dir, "keep", id, "--expect", "502", "--no-sandbox");
    assert.equal(kept.status, 0, kept.out);
    assert.match(kept.out, /fixed \(expected failure: status 502/);
    const checked = reproit(app.dir, "check", "--no-sandbox");
    assert.equal(checked.status, 0, checked.out);
    rmSync(join(app.dir, fix));
    const reverted = reproit(app.dir, "check", "--no-sandbox");
    assert.ok(reverted.status !== 0 && reverted.out.includes("FAIL still_fails"), reverted.out);
  });
}

// Trial 38 (decision 328): health checks run while the INSERT waits, and
// the next start makes a sealed crash object. Seeded replay of the
// lock_timeout fix started the target first, ended the health checks at the
// recorded wait of the target, and each read of the object masked it again,
// so no proof held.
void test("trial 38: requests during the wait replay with the lock_timeout fix of a sealed crash, and keep holds the 502", { skip: PG_SKIP, timeout: TEST_MS }, async () => {
  const fixture = "insert-fastify.ts";
  const app = { dir: project(fixture, ["pg"]), fixture, env: { DATABASE_URL: postgres?.url ?? "" } };
  // As trial 38: the INSERT holds a short value of a masked field (the
  // address "x"), which the sealed object holds clear until the CLI masks it.
  writeFileSync(join(app.dir, "reproit.toml"), `${readFileSync(join(app.dir, "reproit.toml"), "utf8")}\n[redact]\nfields = ["$.email"]\n`);
  let lock: Awaited<ReturnType<typeof pgLock>> | undefined;
  const add = (port: number, id: number, signal: AbortSignal): Promise<Response> => {
    const body = JSON.stringify({ id, email: "x" });
    return fetch(`http://127.0.0.1:${port}/customers`, { method: "POST", headers: { "content-type": "application/json" }, body, signal });
  };
  const waiting = async (port: number, requests: AbortController): Promise<void> => {
    for (const id of [381, 382]) assert.equal((await add(port, id, AbortSignal.timeout(WAIT_MS))).status, 201);
    lock = await pgLock(INSERT);
    add(port, 38, requests.signal).catch(() => undefined);
    await lock.waits();
    for (let i = 0; i < 6; i += 1) {
      const ready = await fetch(`http://127.0.0.1:${port}/ready`, { signal: AbortSignal.timeout(WAIT_MS) });
      assert.equal(ready.status, 200);
      await pause(500);
    }
  };
  await recordCrash(app, waiting, async () => lock?.release(), randomBytes(32).toString("hex"));
  const folder = join(app.dir, ".reproit", "captures");
  let id: string | undefined;
  for (const file of readdirSync(folder).filter((f) => f.endsWith(".json"))) {
    if ((await readCapture(join(folder, file))).startsWith('{"sealed_crash":')) id = file.slice(0, -5);
  }
  assert.ok(id, "no sealed crash object");
  // A developer has the private key, not the mask key of the servers.
  const maskKey = process.env.REPROIT_REDACT_KEY;
  delete process.env.REPROIT_REDACT_KEY;
  try {
    // The proof that the unchanged app fails, which keep needs (decision 259).
    assertStillWaits(app.dir, id);
    writeFileSync(join(app.dir, "lock-timeout"), "");
    const ended = fixVerdict(app.dir, id);
    assert.deepEqual([ended.verdict, ended.seeded], ["different_failure", true], ended.detail);
    assert.match(ended.detail, /status 502/);
    const kept = reproit(app.dir, "keep", id, "--expect", "502", "--no-sandbox");
    assert.equal(kept.status, 0, kept.out);
    const checked = reproit(app.dir, "check", "--no-sandbox");
    assert.equal(checked.status, 0, checked.out);
  } finally {
    process.env.REPROIT_REDACT_KEY = maskKey;
  }
});

void test("a statement that waits for a pool client is pending", { skip: PG_SKIP, timeout: TEST_MS }, async () => {
  const app = pgApp();
  const lock = await pgLock();
  const COUNT = "SELECT count(*) FROM customers";
  // The pool has one client: the first request holds it on the locked table.
  const waiting = async (port: number, requests: AbortController): Promise<void> => {
    send(port, `/pooled/by-email/${EMAIL}`, requests);
    await lock.waits();
    send(port, "/pooled/count", requests);
  };
  const records = await recordCrash(app, waiting, lock.release);
  assert.ok(records.some((json) => json.includes('"t":"pending"') && json.includes(COUNT)), records.join("\n"));
  const capture = await pendingCapture(app.dir, "GET /pooled/count", isQuery(COUNT));
  assertStillWaits(app.dir, capture.id);
});

void test("the client timeouts of fetch and http.request end pending requests in replay", { timeout: TEST_MS }, async () => {
  // An upstream that takes each request and never answers.
  let received = 0;
  const upstream = createHttpServer(() => {
    received += 1;
  });
  await new Promise<void>((resolve) => upstream.listen(0, "127.0.0.1", resolve));
  const address = upstream.address();
  const url = `http://127.0.0.1:${typeof address === "object" && address ? address.port : 0}`;
  const app = { dir: project("upstream.ts", []), fixture: "upstream.ts", env: { UPSTREAM_URL: url } };
  const waiting = async (port: number, requests: AbortController): Promise<void> => {
    send(port, "/upstream", requests);
    await until("the three requests reach the upstream", () => Promise.resolve(received >= 3 ? true : undefined));
  };
  const release = async (): Promise<void> => {
    upstream.closeAllConnections();
    await new Promise((resolve) => upstream.close(resolve));
  };
  await recordCrash(app, waiting, release);
  const capture = await pendingCapture(app.dir, "GET /upstream", (effect) => effect.kind === "http");
  assert.equal(capture.target.effects.filter((effect) => effect.end === "missing").length, 3, JSON.stringify(capture.target.effects));
  assertStillWaits(app.dir, capture.id);
  assertFixed(app.dir, capture.id);
});

void test("a mysql2 query pending at a kill replays as the crash, and its timeout fixes it", { skip: MYSQL_SKIP, timeout: TEST_MS }, async () => {
  const app = { dir: project("customers-mysql.ts", ["mysql2"]), fixture: "customers-mysql.ts", env: { MYSQL_URL: mysqlServer?.url ?? "" } };
  const lock = await mysql.createConnection({ uri: mysqlServer?.url ?? "", connectTimeout: WAIT_MS });
  await lock.query("LOCK TABLES customers WRITE");
  const sql = `SELECT count(*) AS n FROM information_schema.processlist WHERE state LIKE 'Waiting for table%' AND info LIKE '${BY_EMAIL}%'`;
  const waiting = async (port: number, requests: AbortController): Promise<void> => {
    send(port, `/customers/by-email/${EMAIL}`, requests);
    await until("the query waits for the lock", async () => {
      const [rows] = await withMysql((connection) => connection.query<mysql.RowDataPacket[]>(sql));
      return Number(rows[0]?.n) > 0 ? true : undefined;
    });
  };
  const release = async (): Promise<void> => {
    try {
      await lock.query("UNLOCK TABLES");
    } finally {
      await lock.end();
    }
  };
  const records = await recordCrash(app, waiting, release);
  assert.ok(records.some((json) => json.includes('"t":"pending"') && json.includes(BY_EMAIL)), records.join("\n"));
  const capture = await pendingCapture(app.dir, "GET /customers/by-email/", isQuery(BY_EMAIL));
  assertStillWaits(app.dir, capture.id);
  assertSeededStillWaits(app.dir, capture.id);
  // The fix adds a MAX_EXECUTION_TIME hint, a changed query, so it runs seeded.
  writeFileSync(join(app.dir, "lock-timeout"), "");
  assertFixedSeededAndKept(app.dir, capture.id);
  rmSync(join(app.dir, "lock-timeout"));
  assertFixed(app.dir, capture.id);
});

const isCache = (command: string) => (effect: Effect): boolean => effect.call.command === command;

void test("a Redis BLPOP pending at a kill waits on the empty seeded list, and its timeout fixes it", { skip: REDIS_SKIP, timeout: TEST_MS }, async () => {
  const url = redisServer?.url ?? "";
  const app = { dir: project("jobs-redis.ts", ["ioredis"]), fixture: "jobs-redis.ts", env: { REDIS_URL: url } };
  const watcher = new Redis(url, { lazyConnect: true, connectTimeout: WAIT_MS, commandTimeout: WAIT_MS });
  await watcher.connect();
  const waiting = async (port: number, requests: AbortController): Promise<void> => {
    send(port, "/jobs/next", requests);
    const blocked = async (): Promise<true | undefined> => (String(await watcher.client("LIST")).includes("cmd=blpop") ? true : undefined);
    await until("the BLPOP waits", blocked);
  };
  try {
    await recordCrash(app, waiting, () => Promise.resolve());
  } finally {
    watcher.disconnect();
  }
  const capture = await pendingCapture(app.dir, "GET /jobs/next", isCache("BLPOP"));
  assertStillWaits(app.dir, capture.id);
  assertSeededStillWaits(app.dir, capture.id);
  // The fix gives BLPOP a timeout, a changed call, so it runs seeded.
  writeFileSync(join(app.dir, "fixed"), "");
  assertFixedSeededAndKept(app.dir, capture.id);
});

void test("a Redis GET to a server that does not answer is held by a paused seeded Redis, and a command timeout fixes it", { timeout: TEST_MS }, async () => {
  const silent = await silentServer();
  const app = { dir: project("jobs-redis.ts", ["ioredis"]), fixture: "jobs-redis.ts", env: { REDIS_URL: `redis://127.0.0.1:${silent.port}` } };
  const waiting = async (port: number, requests: AbortController): Promise<void> => {
    send(port, "/sessions/7", requests);
    await pause(300);
  };
  await recordCrash(app, waiting, silent.close);
  const capture = await pendingCapture(app.dir, "GET /sessions/", isCache("GET"));
  assertStillWaits(app.dir, capture.id);
  if (!REDIS_SKIP) assertSeededStillWaits(app.dir, capture.id);
  // ioredis's commandTimeout changes no call: replay ends the pending GET
  // with the client's own timer and error.
  writeFileSync(join(app.dir, "fixed"), "");
  const { verdict, detail } = fixVerdict(app.dir, capture.id);
  assert.equal(verdict, "fixed", detail);
  if (REDIS_SKIP) return;
  const seeded = seededVerdict(app.dir, capture.id);
  assert.deepEqual([seeded.verdict, seeded.seeded], ["fixed", true], seeded.detail);
});

void test("a MongoDB insert to a server that does not answer is held by a seeded collection lock, and maxTimeMS fixes it", { skip: MONGO_SKIP, timeout: TEST_MS }, async () => {
  const silent = await silentServer();
  const app = { dir: project("orders-mongo.ts", ["mongodb"]), fixture: "orders-mongo.ts", env: { MONGO_URL: `mongodb://127.0.0.1:${silent.port}/?directConnection=true` } };
  const waiting = async (port: number, requests: AbortController): Promise<void> => {
    send(port, "/orders/add/MUG-1", requests);
    await pause(300);
  };
  await recordCrash(app, waiting, silent.close);
  const isInsert = (effect: Effect): boolean => effect.call.sql?.includes('"op":"insert"') ?? false;
  const capture = await pendingCapture(app.dir, "GET /orders/add/", isInsert);
  assertStillWaits(app.dir, capture.id);
  assertSeededStillWaits(app.dir, capture.id);
  // maxTimeMS is part of the insert command, so the fix runs seeded.
  writeFileSync(join(app.dir, "fixed"), "");
  assertFixedSeededAndKept(app.dir, capture.id);
});

/** Cuts the journal of the killed process at its first pending record, as a
 * lost tail or a call too new for a pending record leaves it (decision 266). */
function cutAtPending(dir: string): void {
  const journals = join(dir, ".reproit", "journal");
  const name = readdirSync(journals).find((file) => file.endsWith(".journal"));
  assert.ok(name, "no journal");
  const path = join(journals, name);
  const bytes = readFileSync(path);
  const pending = journalRecords(bytes).find((record) => record.text.includes('"t":"pending"'));
  assert.ok(pending, "no pending record");
  bytes.writeUInt32LE(0, pending.at);
  writeFileSync(path, bytes);
}

/** The one crash capture of `name`, and the kinds of its target effects. */
async function endedCapture(dir: string, name: string): Promise<{ capture: Capture; kinds: string[] }> {
  const found = (await crashCaptures(dir)).filter(({ capture }) => capture.target.name.startsWith(name));
  assert.equal(found.length, 1, `crash captures of ${name}`);
  const { capture, text } = found[0]!;
  assertNoEmail(text, "the crash capture");
  return { capture, kinds: capture.target.effects.map((effect) => effect.kind) };
}

/** The unchanged app ends at the end of the recording as the crash, and
 * `keep` keeps the capture. */
function assertEndsAtRecordingEnd(dir: string, id: string, seeded: boolean): void {
  const found = fixVerdict(dir, id);
  assert.deepEqual([found.verdict, found.seeded], ["still_fails", seeded], found.detail);
  assert.match(found.detail, /replay reached the crash: the recording ends before/);
  const kept = reproit(dir, "keep", id, "--no-sandbox");
  assert.equal(kept.status, 0, kept.out);
}

function endApp(env: Record<string, string>): App {
  return { dir: project("customers-end.ts", ["mongodb"]), fixture: "customers-end.ts", env };
}

void test("a crash target that holds no MongoDB call ends at the end of its recording", { timeout: TEST_MS }, async () => {
  const silent = await silentServer();
  const app = endApp({ MONGO_URL: `mongodb://127.0.0.1:${silent.port}/?directConnection=true` });
  const waiting = async (port: number, requests: AbortController): Promise<void> => {
    send(port, "/customers/new/ada", requests);
    await pause(300);
  };
  const release = async (): Promise<void> => {
    await silent.close();
    cutAtPending(app.dir);
  };
  await recordCrash(app, waiting, release);
  const { capture, kinds } = await endedCapture(app.dir, "GET /customers/new/");
  assert.ok(kinds.includes("random") && !kinds.includes("database"), kinds.join(", "));
  // Strict replay leaves the insert to seeded replay, which has no MongoDB.
  assertEndsAtRecordingEnd(app.dir, capture.id, true);
});

void test("a memory pressure capture that holds no MongoDB call ends at the end of its recording", { timeout: TEST_MS }, async () => {
  const silent = await silentServer();
  const dir = project("customers-end.ts", ["mongodb"]);
  const group = join(dir, "cgroup");
  mkdirSync(group);
  // A limit that replay of the request stays far below.
  writeFileSync(join(group, "memory.max"), `${8 * 1024 ** 3}\n`);
  writeFileSync(join(group, "memory.current"), "100\n");
  const env = { MONGO_URL: `mongodb://127.0.0.1:${silent.port}/?directConnection=true`, REPROIT_MEMORY_CGROUP: group };
  const app = { dir, fixture: "customers-end.ts", env };
  const requests = new AbortController();
  const { child, port } = await startApp(app, journalKey);
  try {
    send(port, "/customers/new/ada", requests);
    const pressure = async (): Promise<true | undefined> => ((await crashCaptures(dir)).length > 0 ? true : undefined);
    await until("the memory pressure capture", pressure);
  } finally {
    requests.abort();
    await killApp(child, "SIGKILL");
    await silent.close();
  }
  const { capture, kinds } = await endedCapture(dir, "GET /customers/new/");
  assert.match(JSON.stringify(capture.crash), /memory_pressure/);
  assert.ok(kinds.includes("random") && !kinds.includes("database"), kinds.join(", "));
  assertEndsAtRecordingEnd(dir, capture.id, true);
});

void test("a crash target that ends before a call that the prefix holds ends there", { timeout: TEST_MS }, async () => {
  // A partner that answers the first call and never the next ones.
  let calls = 0;
  const partner = createHttpServer((_request, response) => {
    calls += 1;
    if (calls === 1) response.writeHead(200).end();
  });
  await new Promise<void>((resolve) => partner.listen(0, "127.0.0.1", resolve));
  const address = partner.address();
  const url = `http://127.0.0.1:${typeof address === "object" && address ? address.port : 0}/status/200`;
  const app = endApp({ PARTNER_URL: url, MONGO_URL: "mongodb://127.0.0.1:9/" });
  const waiting = async (port: number, requests: AbortController): Promise<void> => {
    const first = await fetch(`http://127.0.0.1:${port}/partner/check`, { signal: AbortSignal.timeout(WAIT_MS) });
    assert.equal(first.status, 200);
    send(port, "/partner/check", requests);
    await until("the partner call waits", () => Promise.resolve(calls >= 2 ? true : undefined));
  };
  const release = async (): Promise<void> => {
    partner.closeAllConnections();
    await new Promise((resolve) => partner.close(resolve));
    cutAtPending(app.dir);
  };
  await recordCrash(app, waiting, release);
  const { capture, kinds } = await endedCapture(app.dir, "GET /partner/check");
  assert.ok(kinds.includes("clock") && !kinds.includes("http"), kinds.join(", "));
  // Trial 26: the prefix holds the same call, which replay named as made
  // once more.
  const held = capture.prefix.some((op) => op.effects.some((effect) => effect.call.url === url));
  assert.ok(held, JSON.stringify(capture.prefix));
  assertEndsAtRecordingEnd(app.dir, capture.id, false);
});

// Trials 41 and 52 (decision 328): an OOM kill came after the headers of a
// request and before its body. The recording holds no byte of the body.
// Replay sent an empty body, so the app took a path that production never
// took. Now replay sends the recorded length and no byte, as the app saw it.
void test("a crash before the request body came replays as a wait for the body, and a length check fixes it", { timeout: TEST_MS }, async () => {
  const fixture = "body-limit.ts";
  const app = { dir: project(fixture, []), fixture, env: {} };
  const waiting = (port: number): Promise<void> => {
    const socket = connect(port, "127.0.0.1");
    socket.on("error", () => undefined);
    socket.write("POST /notes HTTP/1.1\r\nhost: 127.0.0.1\r\ncontent-type: application/json\r\ncontent-length: 100000\r\n\r\n");
    return Promise.resolve();
  };
  await recordCrash(app, waiting, () => Promise.resolve());
  const [found] = (await crashCaptures(app.dir)).filter(({ capture }) => capture.target.name.startsWith("POST"));
  assert.ok(found, "no crash capture of POST /notes");
  const id = found.capture.id;
  assertStillWaits(app.dir, id);
  assertFixed(app.dir, id);
  const kept = reproit(app.dir, "keep", id, "--no-sandbox");
  assert.equal(kept.status, 0, kept.out);
  const checked = reproit(app.dir, "check", "--no-sandbox");
  assert.equal(checked.status, 0, checked.out);
});
