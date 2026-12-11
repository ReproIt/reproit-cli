// Redaction defaults end to end (step 13 adoption trial). A login reads a
// user row whose email `[redact] fields` masks, and signs a JWT with that
// email. The unchanged app replays each capture as `same`, and the captures,
// the journal, and the spool hold no raw email, token, password hash, reset
// token, custom auth header, or query token. Only `$.email` is configured:
// the secret names are redacted by default. Postgres is
// REPROIT_TEST_POSTGRES_URL or a Docker container (servers.ts), and the test
// skips only when neither is there. Needs `npm run build:native`. A
// second test signs up with a bcrypt hash and a generated reset code bound
// as positional INSERT parameters, then logs in.
import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import { existsSync, readdirSync, readFileSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { after, before, test } from "node:test";
import { fileURLToPath } from "node:url";

import pg from "pg";

import { localSink, readCapture, readJournal, readSpooled, sinkKey } from "./keys.ts";
import { appPort } from "./port.ts";
import { killApp, projectWithApp } from "./project.ts";
import { pgQuery, serversMissing, startServer, type TestServer } from "./servers.ts";

const here = dirname(fileURLToPath(import.meta.url));
const exe = process.platform === "win32" ? "reproit.exe" : "reproit";
const target = process.env.CARGO_TARGET_DIR ?? join(here, "..", "..", "target");
const cli = join(target, "debug", exe);
const EMAIL = "alice@corp.io";
const PASSWORD_HASH = "$2b$10$hashSECRETvalue000000000000000000000000000000000000";
const RESET_TOKEN = "rst_live_SECRET42";
const SESSION = "sess_SECRET_777";
const JWT_SECRET = "jwt-key-SECRET-5150";
const RULES = '[redact]\nfields = ["$.email"]\n';
const SKIP = serversMissing("postgres");
/** A time in milliseconds that passes the Luhn check, as 1 in 10 do. */
const LUHN_MS = 1_796_652_430_127;
let server: TestServer | undefined;
let databaseUrl = "";

const pause = (ms: number): Promise<void> => new Promise((resolve) => setTimeout(resolve, ms));

function files(dir: string): string[] {
  if (!existsSync(dir)) return [];
  // The entry types come with the listing: a stat after it races the app,
  // which renames each `.partial` file when the capture is whole.
  return readdirSync(dir, { withFileTypes: true }).flatMap((entry) => {
    const path = join(dir, entry.name);
    return entry.isDirectory() ? files(path) : [path];
  });
}

before(async () => {
  if (SKIP) return;
  server = await startServer("postgres");
  databaseUrl = server.url;
  const sql = `CREATE TABLE users (id int PRIMARY KEY, email text, password_hash text, reset_token text);
    INSERT INTO users VALUES (1, '${EMAIL}', '${PASSWORD_HASH}', '${RESET_TOKEN}');
    CREATE TABLE accounts (id serial PRIMARY KEY, email text, password_hash text, reset_code text);
    CREATE TABLE events (id int PRIMARY KEY, at timestamptz);
    INSERT INTO events VALUES (1, '${new Date(LUHN_MS).toISOString()}');`;
  await pgQuery(databaseUrl, sql);
}, { timeout: 900_000 });

after(() => server?.close());

const SPOOL_SINK = `[sink]\nurl = "reproit.toml"\n${sinkKey}`;

/** The ID of the stored capture of each route. */
async function captures(dir: string): Promise<Map<string, string>> {
  const folder = join(dir, ".reproit", "captures");
  const found = new Map<string, string>();
  for (const path of files(folder).filter((f) => f.endsWith(".json"))) {
    const capture = JSON.parse(await readCapture(path)) as { id: string; target: { name: string } };
    found.set(capture.target.name, capture.id);
  }
  return found;
}

/** Runs the login app in record mode, logs in, calls `/me` with the token,
 * then ends the app with code 0. Returns the token. */
async function record(dir: string, sink: string): Promise<string> {
  const app = join(dir, "test", "fixtures", "login.ts").replaceAll("\\", "/");
  writeFileSync(join(dir, "reproit.toml"), `[app]\nstart = "node ${app}"\n${sink}${RULES}`);
  const listen = appPort(dir);
  const env = { ...process.env, ...listen.env, DATABASE_URL: databaseUrl, LOGIN_JWT_SECRET: JWT_SECRET,
    REPROIT_REVISION: "abcdef0", REPROIT_MODE: "record", REPROIT_CONFIG: join(dir, "reproit.toml") };
  const child = spawn(process.execPath, [join(dir, "test", "fixtures", "login.ts")], { cwd: dir, env, stdio: "inherit" });
  const exited = new Promise<number | null>((resolve) => child.on("exit", resolve));
  try {
    const port = await listen.port(child);
    const base = `http://127.0.0.1:${port}`;
    for (let attempt = 0; ; attempt += 1) {
      try {
        await fetch(`${base}/quit-not`);
        break;
      } catch (error) {
        if (attempt > 300 || child.exitCode !== null) throw error;
        await pause(100);
      }
    }
    const login = await fetch(`${base}/login`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ email: EMAIL, password: "hunter22-pw" }),
    });
    assert.equal(login.status, 200);
    const { token } = (await login.json()) as { token: string };
    const me = await fetch(`${base}/me?access_token=${token}&page=1`, { headers: { "x-access-token": token, "x-session-id": SESSION } });
    assert.deepEqual(await me.json(), { email: EMAIL, sameToken: true, session: true });
    // The successes are uploaded before the exit (a new path each).
    for (let attempt = 0; attempt < 200 && sink === localSink && (await captures(dir)).size < 2; attempt += 1) await pause(50);
    await fetch(`${base}/quit`);
    assert.equal(await exited, 0);
    return token;
  } finally {
    await killApp(child);
  }
}

function assertNoSecret(label: string, text: string, token: string): void {
  const digest = (value: string): string => createHash("sha256").update(value).digest("hex");
  for (const secret of [EMAIL, token, digest(token), PASSWORD_HASH, RESET_TOKEN, SESSION, JWT_SECRET, digest(JWT_SECRET)]) {
    assert.ok(!text.includes(secret), `${secret} in ${label}`);
  }
}

void test("a login with a redacted email replays as same and stores no secret", { skip: SKIP }, async () => {
  assert.ok(existsSync(cli), `build the CLI first: ${cli}`);
  const dir = projectWithApp(["pg"]);
  const token = await record(dir, localSink);
  const folder = join(dir, ".reproit", "captures");
  for (const path of files(folder)) assertNoSecret(path, await readCapture(path), token);
  const routes = await captures(dir);
  const ids = ["POST /login", "GET /me"].map((route) => routes.get(route) ?? `no capture of ${route}`);
  const result = spawnSync(cli, ["check", "--json", ...ids], { cwd: dir, encoding: "utf8" });
  const verdicts = JSON.parse(result.stdout) as { route: string; verdict: string; detail: string }[];
  assert.equal(verdicts.length, 2, result.stderr);
  for (const verdict of verdicts) assert.equal(verdict.verdict, "same", `${verdict.route}: ${verdict.detail}`);

  // A sink that fails keeps the captures in the spool, and the spool keeps
  // the journal.
  const spooled = projectWithApp(["pg"]);
  const second = await record(spooled, SPOOL_SINK);
  const left = files(join(spooled, ".reproit", "journal"));
  assert.ok(left.some((name) => name.endsWith(".journal")), `a spool keeps the journal: ${left.join(" ")}`);
  assert.ok(left.some((name) => name.endsWith(".capture")), `the captures are spooled: ${left.join(" ")}`);
  for (const name of left) {
    const bytes = readFileSync(name);
    // A sealed capture hides any secret, so the check reads it opened too.
    const opened = name.endsWith(".capture") ? await readSpooled(bytes) : "";
    const journaled = name.endsWith(".journal") ? readJournal(bytes).join("\n") : "";
    const text = bytes.toString("latin1") + opened + journaled;
    assertNoSecret(name, text, second);
    if (name.endsWith(".journal")) assert.ok(text.includes("POST /login") && text.includes("jwt_sign"), "the requests are journaled");
  }
});

/** Statements that wait for a table lock, from another client: a transaction sees one snapshot
 * of pg_stat_activity. */
async function lockWaiters(table: string): Promise<number> {
  const sql = `SELECT count(*)::int AS n FROM pg_stat_activity
    WHERE wait_event_type = 'Lock' AND query LIKE 'INSERT INTO ${table}%'`;
  return Number((await pgQuery(databaseUrl, sql))[0]?.n ?? 0);
}

/** A held call stays in flight this long after it waits for the lock: many disk ticks (100 ms),
 * so a loaded machine also writes its pending record. */
const HELD_MS = 1_500;

/** Sends the signup while a lock on the table makes its INSERT wait, so the journal gets a
 * pending record of the INSERT (decision 347). Without the lock, a pending record is written
 * only for a call that still waits at a tick. The journal of a live app is locked, and Windows
 * refuses other readers, so the caller reads the record after the app ends. */
async function heldInsert(signup: () => Promise<Response>): Promise<void> {
  const lock = new pg.Client({ connectionString: databaseUrl });
  await lock.connect();
  let answer: Promise<Response> | undefined;
  try {
    await lock.query("BEGIN");
    await lock.query("LOCK TABLE accounts IN SHARE MODE");
    answer = signup();
    // When an assertion below fails, the app is ended and this fetch fails. Without a handler,
    // that failure is an unhandled rejection that hides the assertion. A signup that ends is
    // checked by the await at the end.
    answer.catch(() => undefined);
    let waiters = 0;
    for (let attempt = 0; attempt < 600 && waiters === 0; attempt += 1) {
      await pause(50);
      waiters = await lockWaiters("accounts");
    }
    assert.ok(waiters > 0, "the signup INSERT waits for the table lock");
    await pause(HELD_MS);
  } finally {
    await lock.query("COMMIT");
    await lock.end();
  }
  assert.ok(answer, "the signup was sent");
  assert.equal((await answer).status, 201);
}

/** The pending record of the signup INSERT in the journals of an ended app. */
function pendingInsert(journals: string[]): string {
  const records = journals.filter((name) => name.endsWith(".journal")).flatMap((name) => readJournal(readFileSync(name)));
  const pending = records.find((text) => text.startsWith('{"t":"pending"') && text.includes("INSERT INTO accounts"));
  assert.ok(pending, `the held INSERT has a pending record: ${journals.join(" ")}`);
  return pending;
}

/** Runs the signup app in record mode, signs up and logs in, then ends the
 * app with code 0. Only the default rules and `$.reset_code` are set. With
 * `hold`, the signup INSERT waits for a table lock (`heldInsert`). */
async function recordSignup(dir: string, sink: string, hold = false): Promise<void> {
  const app = join(dir, "test", "fixtures", "signup.ts").replaceAll("\\", "/");
  const rules = '[redact]\nfields = ["$.email", "$.password", "$.token", "$.reset_code"]\n';
  writeFileSync(join(dir, "reproit.toml"), `[app]\nstart = "node ${app}"\n${sink}${rules}`);
  const listen = appPort(dir);
  const env = { ...process.env, ...listen.env, DATABASE_URL: databaseUrl, REPROIT_REVISION: "abcdef0",
    REPROIT_MODE: "record", REPROIT_CONFIG: join(dir, "reproit.toml") };
  const child = spawn(process.execPath, [app], { cwd: dir, env, stdio: "inherit" });
  const exited = new Promise<number | null>((resolve) => child.on("exit", resolve));
  try {
    const port = await listen.port(child);
    const base = `http://127.0.0.1:${port}`;
    for (let attempt = 0; ; attempt += 1) {
      try {
        await fetch(`${base}/quit-not`);
        break;
      } catch (error) {
        if (attempt > 300 || child.exitCode !== null) throw error;
        await pause(100);
      }
    }
    const post = (path: string): Promise<Response> => fetch(`${base}${path}`, { method: "POST",
      headers: { "content-type": "application/json" }, body: JSON.stringify({ email: "carol@corp.io", password: "hunter22-pw" }) });
    if (hold) await heldInsert(() => post("/signup"));
    else assert.equal((await post("/signup")).status, 201);
    assert.deepEqual(await (await post("/login")).json(), { valid: true });
    for (let attempt = 0; attempt < 200 && sink === localSink && (await captures(dir)).size < 2; attempt += 1) await pause(50);
    await fetch(`${base}/quit`);
    assert.equal(await exited, 0);
  } finally {
    await killApp(child);
  }
}

/** The stored password hashes and reset codes. */
async function storedSecrets(): Promise<string[]> {
  const rows = await pgQuery(databaseUrl, "SELECT password_hash, reset_code FROM accounts");
  const secrets = rows.flatMap((row) => [String(row.password_hash), String(row.reset_code)]);
  assert.ok(secrets.length >= 2 && secrets.every((s) => s.length >= 8), JSON.stringify(rows));
  return secrets;
}

// Regression (step 13 adoption trial): the bcrypt hash and a generated reset
// code, both bound as positional INSERT parameters, were stored.
void test("a bcrypt hash and a positional reset code are masked, and replay gives same", { skip: SKIP }, async () => {
  const dir = projectWithApp(["pg", "bcrypt"]);
  await recordSignup(dir, localSink);
  const secrets = await storedSecrets();
  const paths = files(join(dir, ".reproit", "captures"));
  const stored = await Promise.all(paths.map(readCapture));
  for (const [index, text] of stored.entries()) for (const secret of secrets) assert.ok(!text.includes(secret), `${secret} in ${paths[index]}`);
  assert.ok(stored.some((text) => /\$2b\$04\$redacted/.test(text)), "the hash keeps its shape");
  const routes = await captures(dir);
  const ids = ["POST /signup", "POST /login"].map((route) => routes.get(route) ?? `no capture of ${route}`);
  const result = spawnSync(cli, ["check", "--json", ...ids], { cwd: dir, encoding: "utf8" });
  const verdicts = JSON.parse(result.stdout) as { route: string; verdict: string; detail: string }[];
  assert.equal(verdicts.length, 2, result.stderr);
  for (const verdict of verdicts) assert.equal(verdict.verdict, "same", `${verdict.route}: ${verdict.detail}`);

  const spooled = projectWithApp(["pg", "bcrypt"]);
  // Regression (a loaded Windows machine): the pending record of the INSERT kept the reset code
  // in clear, because the engine read a rule column only in an effect record (decision 347).
  await recordSignup(spooled, SPOOL_SINK, true);
  const left = files(join(spooled, ".reproit", "journal"));
  assert.ok(left.some((name) => name.endsWith(".capture")), `the captures are spooled: ${left.join(" ")}`);
  const pending = pendingInsert(left);
  const all = await storedSecrets();
  for (const secret of all) assert.ok(!pending.includes(secret), `${secret} in the pending record ${pending}`);
  for (const name of left) {
    const bytes = readFileSync(name);
    const opened = name.endsWith(".capture") ? await readSpooled(bytes) : "";
    const journaled = name.endsWith(".journal") ? readJournal(bytes).join("\n") : "";
    const text = bytes.toString("latin1") + opened + journaled;
    for (const secret of all) assert.ok(!text.includes(secret), `${secret} in ${name}`);
    if (name.endsWith(".journal")) assert.ok(text.includes("bcrypt_hash") && text.includes("INSERT INTO accounts"), "the requests are journaled");
  }
});

/** Runs the dated app in record mode, reads `/event`, then ends the app with
 * code 0. Returns the answer. */
async function recordDated(dir: string): Promise<unknown> {
  const app = join(dir, "test", "fixtures", "dated.ts").replaceAll("\\", "/");
  writeFileSync(join(dir, "reproit.toml"), `[app]\nstart = "node ${app}"\n${localSink}`);
  const listen = appPort(dir);
  const env = { ...process.env, ...listen.env, DATABASE_URL: databaseUrl, REPROIT_REVISION: "abcdef0",
    REPROIT_MODE: "record", REPROIT_CONFIG: join(dir, "reproit.toml") };
  const child = spawn(process.execPath, [app], { cwd: dir, env, stdio: "inherit" });
  const exited = new Promise<number | null>((resolve) => child.on("exit", resolve));
  try {
    const port = await listen.port(child);
    const base = `http://127.0.0.1:${port}`;
    for (let attempt = 0; ; attempt += 1) {
      try {
        await fetch(`${base}/quit-not`);
        break;
      } catch (error) {
        if (attempt > 300 || child.exitCode !== null) throw error;
        await pause(100);
      }
    }
    const answer: unknown = await (await fetch(`${base}/event`)).json();
    for (let attempt = 0; attempt < 200 && (await captures(dir)).size < 1; attempt += 1) await pause(50);
    await fetch(`${base}/quit`);
    assert.equal(await exited, 0);
    return answer;
  } finally {
    await killApp(child);
  }
}

// Regression (decision 249): the card rule masked a row date of the pg hook
// (`$date_ms`) whose milliseconds pass the Luhn check, and replay gave the
// app a string, so `toISOString` threw.
void test("a row date that passes the Luhn check stays a date, and replay gives same", { skip: SKIP }, async () => {
  const dir = projectWithApp(["pg"]);
  const answer = await recordDated(dir);
  assert.deepEqual(answer, { at: new Date(LUHN_MS).toISOString(), ms: LUHN_MS });
  type Dated = { target: { name: string; effects: { result: { ok?: { rows?: unknown[] } } }[];
    outcome: { body: { value?: { ms?: unknown } } } } };
  const paths = files(join(dir, ".reproit", "captures")).filter((f) => f.endsWith(".json"));
  const all = await Promise.all(paths.map(async (path) => JSON.parse(await readCapture(path)) as Dated));
  const capture = all.find((each) => each.target.name === "GET /event");
  assert.ok(capture, "a capture of GET /event");
  const rows = capture.target.effects.flatMap((effect) => effect.result.ok?.rows ?? []);
  assert.deepEqual(rows, [{ id: 1, at: { $date_ms: LUHN_MS } }], "the typed date stays raw");
  const ms = capture.target.outcome.body.value?.ms;
  assert.ok(typeof ms === "string" && ms.startsWith("redacted-"), `a plain number that passes the Luhn check is masked: ${String(ms)}`);
  const id = (await captures(dir)).get("GET /event") ?? "no capture of GET /event";
  const result = spawnSync(cli, ["check", "--json", id], { cwd: dir, encoding: "utf8" });
  const verdicts = JSON.parse(result.stdout) as { route: string; verdict: string; detail: string }[];
  assert.equal(verdicts.length, 1, result.stderr);
  assert.equal(verdicts[0]?.verdict, "same", verdicts[0]?.detail);
});
