// Trial 20 in Node.js (decisions 240 and 241). A request waits for a query
// on a locked table, and the process is killed. The next start makes a
// crash capture in which the query is pending, not missing. `fix` gives
// `still_fails` for the app that still waits, and `fixed` for the fix that
// adds pg's `query_timeout`. `keep` and `check` pass. Trial 21 (decision
// 255): the same with Fastify and pino, where a log line reads the clock
// after each response, also from a sealed crash object. The email in the path
// and in the query parameter is in no journal record, no capture, and no
// output of `bugs`, `fix`, `keep`, or `check`. Also: a next start that
// cannot open the old journal key makes a sealed crash object that replays
// the same, a statement that waits for a pool client is pending, the client
// timeouts of fetch, http.request, and mysql2 end a pending call in replay.
// Postgres and MySQL are REPROIT_TEST_<KIND>_URL or Docker containers
// (servers.ts). Needs `npm run build:native`.
import assert from "node:assert/strict";
import { type ChildProcess, spawn, spawnSync } from "node:child_process";
import { randomBytes } from "node:crypto";
import { existsSync, readdirSync, readFileSync, writeFileSync } from "node:fs";
import { createServer as createHttpServer } from "node:http";
import { createServer } from "node:net";
import { dirname, join } from "node:path";
import { after, before, test } from "node:test";
import { fileURLToPath } from "node:url";

import mysql from "mysql2/promise.js";
import pg from "pg";

import { localSink, readCapture, readJournal } from "./keys.ts";
import { killApp, projectWithApp } from "./project.ts";
import { pgQuery, serversMissing, startServer, type TestServer } from "./servers.ts";

const sdk = join(dirname(fileURLToPath(import.meta.url)), "..");
const target = process.env.CARGO_TARGET_DIR ?? join(sdk, "..", "target");
const cli = join(target, "debug", process.platform === "win32" ? "reproit.exe" : "reproit");
const PG_SKIP = serversMissing("postgres");
const MYSQL_SKIP = serversMissing("mysql");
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
  await Promise.all([startPg(), startMysql()]);
}, { timeout: 900_000 });

after(async () => {
  await Promise.all([postgres?.close(), mysqlServer?.close()]);
});

const pause = (ms: number): Promise<void> => new Promise((resolve) => setTimeout(resolve, ms));

async function freePort(): Promise<number> {
  return new Promise((resolve) => {
    const listener = createServer().listen(0, "127.0.0.1", () => {
      const address = listener.address();
      listener.close(() => resolve(typeof address === "object" && address ? address.port : 0));
    });
  });
}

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
  const dir = projectWithApp(packages);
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
  const port = await freePort();
  const env = { ...process.env, ...app.env, PORT: String(port), REPROIT_REVISION: "abcdef0", REPROIT_MODE: "record", REPROIT_JOURNAL_KEY: key };
  const path = join(app.dir, "test", "fixtures", app.fixture);
  const child = spawn(process.execPath, [path], { cwd: app.dir, env, stdio: ["ignore", "ignore", "inherit"] });
  const ready = async (): Promise<true | undefined> =>
    (await fetch(`http://127.0.0.1:${port}/ready`, { signal: AbortSignal.timeout(WAIT_MS) }).catch(() => null))?.ok ? true : undefined;
  try {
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
  call: { sql?: string; url?: string };
  pending_ms?: number;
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
  assert.ok(waited.length > 0 && waited.every((effect) => (effect.pending_ms ?? 0) >= 1_000), JSON.stringify(capture.target.effects));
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

/** The verdict and the detail of `fix --json`. */
function fixVerdict(dir: string, id: string): { verdict: string; detail: string } {
  const fixed = reproit(dir, "fix", id, "--no-sandbox", "--json");
  const found = JSON.parse(fixed.stdout || "{}") as { verdict?: string; detail?: string };
  assert.ok(found.verdict, `no verdict: ${fixed.out}`);
  return { verdict: found.verdict, detail: found.detail ?? "" };
}

/** Replay waited for the pending call until the recorded crash. */
function assertStillWaits(dir: string, id: string): void {
  const { verdict, detail } = fixVerdict(dir, id);
  assert.equal(verdict, "still_fails", detail);
  assert.match(detail, /still waited for the call that was pending/);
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
  reproit(dir, "fix", id, "--no-sandbox");
  assertFixed(dir, id);
  reproit(dir, "fix", id, "--no-sandbox");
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

/** An exclusive lock on the customers table of Postgres. */
async function pgLock(): Promise<{ waits: () => Promise<void>; release: () => Promise<void> }> {
  const lock = new pg.Client({ connectionString: postgres?.url, connectionTimeoutMillis: WAIT_MS, query_timeout: WAIT_MS });
  await lock.connect();
  await lock.query("BEGIN; LOCK TABLE customers IN ACCESS EXCLUSIVE MODE");
  const sql = `SELECT count(*)::int AS n FROM pg_stat_activity WHERE wait_event_type = 'Lock' AND query LIKE '${BY_EMAIL}%'`;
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
  assert.equal(capture.target.effects.filter((effect) => effect.pending_ms !== undefined).length, 3, JSON.stringify(capture.target.effects));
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
  assertFixed(app.dir, capture.id);
});
