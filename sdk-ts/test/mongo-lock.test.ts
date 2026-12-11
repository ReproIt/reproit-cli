// Trial 33 (decision 302): another transaction holds the lock of a
// customer document. The app's update in `withTransaction` waits on it and
// retries, and the process is killed. The crash capture held more effects
// than the limit, so the CLI refused it everywhere. Now the capture keeps
// the limit and is readable: `bugs` lists it (decision 302). Replay plays
// the update up to the cut at the limit (decision 306): the unchanged app
// is still there at the crash, and a fix that bounds the retries gives 503,
// which `keep --expect 503` and `check` hold.
// Needs `npm run build:native` and Docker for the replica set.
import assert from "node:assert/strict";
import { type ChildProcess, spawn, spawnSync } from "node:child_process";
import { randomBytes } from "node:crypto";
import { existsSync, readdirSync, readFileSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { after, before, test } from "node:test";
import { fileURLToPath } from "node:url";

import { MongoClient } from "mongodb";

import { journalKey, localSink, readCapture, readJournal } from "./keys.ts";
import { appPort } from "./port.ts";
import { killApp, projectWithApp } from "./project.ts";
import { MONGO_RS_SKIP, startMongoReplicaSet } from "./servers.ts";

const sdk = join(dirname(fileURLToPath(import.meta.url)), "..");
const target = process.env.CARGO_TARGET_DIR ?? join(sdk, "..", "target");
const cli = join(target, "debug", process.platform === "win32" ? "reproit.exe" : "reproit");
const WAIT_MS = 30_000;
const CLI_MS = 300_000;
/** As trial 33: the update retries until it holds more effects than the
 * limit of 1,024. Each retry reads the clock twice, draws a random number,
 * and sends the update and the abort: about 21 effects a second. */
const HELD_MS = 60_000;
const SEALED = '{"sealed_crash":';
const DB = `rt_${randomBytes(4).toString("hex")}`;

let server: { url: string; close: () => Promise<void> } | undefined;

before(async () => {
  if (MONGO_RS_SKIP) return;
  server = await startMongoReplicaSet([DB]);
  const client = new MongoClient(server.url);
  try {
    await client.db(DB).collection<{ _id: number; name: string }>("customers").insertOne({ _id: 1, name: "Ann" });
    await client.db(DB).createCollection("added");
    await client.db(DB).createCollection("customers55");
  } finally {
    await client.close();
  }
}, { timeout: 900_000 });
after(() => server?.close());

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

async function start(dir: string, key: string, fixture = "locked-mongo.ts"): Promise<{ child: ChildProcess; port: number }> {
  const listen = appPort(dir);
  const env = { ...process.env, ...listen.env, REPROIT_REVISION: "abcdef0", REPROIT_MODE: "record", REPROIT_JOURNAL_KEY: key,
    MONGO_URL: server?.url ?? "", MONGO_DB: DB };
  const child = spawn(process.execPath, [join(dir, "test", "fixtures", fixture)], { cwd: dir, env, stdio: ["ignore", "ignore", "inherit"] });
  try {
    const port = await listen.port(child);
    const ready = async (): Promise<true | undefined> =>
      (await fetch(`http://127.0.0.1:${port}/ready`, { signal: AbortSignal.timeout(WAIT_MS) }).catch(() => null))?.ok ? true : undefined;
    await until("the app serves", ready);
    return { child, port };
  } catch (error) {
    await killApp(child, "SIGKILL");
    throw error;
  }
}

function reproit(dir: string, ...args: string[]): { status: number | null; stdout: string; out: string } {
  const result = spawnSync(cli, args, { cwd: dir, encoding: "utf8", timeout: CLI_MS });
  if (result.error) throw new Error(`reproit ${args.join(" ")} (limit ${CLI_MS} ms): ${result.error.message}`);
  return { status: result.status, stdout: result.stdout, out: result.stdout + result.stderr };
}

/** The count of each record type of the update in the killed journal. */
function journaled(dir: string): Record<string, number> {
  const journals = join(dir, ".reproit", "journal");
  const name = readdirSync(journals).find((file) => file.endsWith(".journal"));
  assert.ok(name, "no journal");
  const records = readJournal(readFileSync(join(journals, name))).map((json) => JSON.parse(json) as { t: string; name?: string; id: string; call?: { kind: string; call: { sql?: string } } });
  const update = records.find((record) => record.t === "begin" && record.name?.startsWith("POST"))?.id;
  const counts: Record<string, number> = {};
  for (const record of records.filter((r) => r.id === update)) {
    const op = /"op":"(\w+)"/.exec(record.call?.call.sql ?? "")?.[1];
    const kind = [record.t, record.call?.kind, op].filter(Boolean).join(":");
    counts[kind] = (counts[kind] ?? 0) + 1;
  }
  return counts;
}

void test("a crash while an update retries on a locked document replays to the cut, and a bounded fix is kept", { skip: MONGO_RS_SKIP, timeout: 900_000 }, async (t) => {
  assert.ok(existsSync(cli), `build the CLI first: ${cli}`);
  const dir = projectWithApp(["mongodb"], "linked");
  const app = join(dir, "test", "fixtures", "locked-mongo.ts").replaceAll("\\", "/");
  writeFileSync(join(dir, "reproit.toml"), `[app]\nstart = "node ${app}"\n${localSink}`);
  const locker = new MongoClient(server?.url ?? "");
  const lock = locker.startSession();
  let { child, port } = await start(dir, journalKey);
  const requests = new AbortController();
  let id: string;
  try {
    lock.startTransaction();
    await locker.db(DB).collection<{ _id: number; name: string }>("customers").updateOne({ _id: 1 }, { $set: { name: "held" } }, { session: lock });
    void fetch(`http://127.0.0.1:${port}/customers/1/rename`, { method: "POST", signal: requests.signal }).catch(() => undefined);
    await pause(HELD_MS);
    await killApp(child, "SIGKILL");
    const counts = journaled(dir);
    t.diagnostic(`journal of the update: ${JSON.stringify(counts)}`);
    assert.equal(counts.incomplete, 1, "the SDK journals why the update is incomplete");
    ({ child, port } = await start(dir, randomBytes(32).toString("hex")));
    const folder = join(dir, ".reproit", "captures");
    const sealed = async (): Promise<string | undefined> => {
      for (const file of existsSync(folder) ? readdirSync(folder).filter((f) => f.endsWith(".json")) : []) {
        if ((await readCapture(join(folder, file))).startsWith(SEALED)) return file.slice(0, -5);
      }
      return undefined;
    };
    id = await until("the sealed crash object", sealed);
  } finally {
    requests.abort();
    await killApp(child, "SIGKILL");
    await lock.abortTransaction().catch(() => undefined);
    await lock.endSession();
    await locker.close();
  }

  const listed = reproit(dir, "bugs", "--captures", "--json");
  assert.equal(listed.status, 0, listed.out);
  const rows = JSON.parse(listed.stdout) as { id: string }[];
  assert.ok(rows.some((row) => row.id === id), listed.out);
  const fixed = reproit(dir, id, "--no-sandbox", "--json");
  const found = JSON.parse(fixed.stdout || "{}") as { verdict?: string; hint?: string };
  assert.equal(found.verdict, "still_fails", fixed.out);
  assert.equal(found.hint, `reproit keep ${id} --no-sandbox --expect <status>`, fixed.out);

  writeFileSync(join(dir, "fixed"), "");
  const kept = reproit(dir, "keep", id, "--expect", "503", "--no-sandbox");
  const held = "fixed (expected failure: status 503";
  assert.ok(kept.status === 0 && kept.out.includes(held), kept.out);
  const checked = reproit(dir, "check", "--no-sandbox");
  assert.ok(checked.status === 0 && checked.out.includes(held), checked.out);
});

// Trial 47 (decision 328): the insert of a transaction ends with LockTimeout
// under `fsyncLock`, and the abort of the driver waits at the kill. Replay
// gave the recorded reply to the operation but not to the session of the
// driver. So the driver skipped the abort and retried with a random delay,
// and replay diverged on `Math.random`.
void test("a crash while a transaction abort waits replays to the crash, and a bounded fix is kept", { skip: MONGO_RS_SKIP, timeout: 900_000 }, async () => {
  assert.ok(existsSync(cli), `build the CLI first: ${cli}`);
  const fixture = "transaction-mongo.ts";
  const dir = projectWithApp(["mongodb"], "linked");
  const app = join(dir, "test", "fixtures", fixture).replaceAll("\\", "/");
  writeFileSync(join(dir, "reproit.toml"), `[app]\nstart = "node ${app}"\n${localSink}`);
  const admin = new MongoClient(server?.url ?? "");
  let { child, port } = await start(dir, journalKey, fixture);
  const requests = new AbortController();
  try {
    // A first write, as in trial 47, so the locked one ends with LockTimeout.
    const first = await fetch(`http://127.0.0.1:${port}/customers`, { method: "POST", signal: AbortSignal.timeout(WAIT_MS) });
    assert.equal(first.status, 201);
    await admin.db("admin").command({ fsync: 1, lock: true });
    void fetch(`http://127.0.0.1:${port}/customers`, { method: "POST", signal: requests.signal }).catch(() => undefined);
    await pause(4_000);
    await killApp(child, "SIGKILL");
    ({ child, port } = await start(dir, journalKey, fixture));
  } finally {
    requests.abort();
    await admin.db("admin").command({ fsyncUnlock: 1 }).catch(() => undefined);
    await admin.close();
  }
  const folder = join(dir, ".reproit", "captures");
  const crashed = async (): Promise<{ id: string; target: { effects: { end: string; call: { sql?: string } }[] } } | undefined> => {
    for (const file of existsSync(folder) ? readdirSync(folder).filter((f) => f.endsWith(".json")) : []) {
      const capture = JSON.parse(await readCapture(join(folder, file))) as { id: string; crash?: unknown; target: { effects: { end: string; call: { sql?: string } }[] } };
      if (capture.crash) return capture;
    }
    return undefined;
  };
  const capture = await until("the crash capture", crashed).finally(() => killApp(child, "SIGKILL"));
  const pending = capture.target.effects.filter((effect) => effect.end === "missing").map((effect) => effect.call.sql);
  assert.ok(pending.some((sql) => sql?.includes('"op":"abortTransaction"')), JSON.stringify(capture.target.effects));

  const fixed = reproit(dir, capture.id, "--no-sandbox", "--json");
  const found = JSON.parse(fixed.stdout || "{}") as { verdict?: string; detail?: string };
  assert.equal(found.verdict, "still_fails", fixed.out);
  assert.match(found.detail ?? "", /still waited for a call with no end/);
  writeFileSync(join(dir, "fixed"), "");
  const kept = reproit(dir, "keep", capture.id, "--expect", "503", "--no-sandbox");
  const held = "fixed (expected failure: status 503";
  assert.ok(kept.status === 0 && kept.out.includes(held), kept.out);
  const checked = reproit(dir, "check", "--no-sandbox");
  assert.ok(checked.status === 0 && checked.out.includes(held), checked.out);
});

// Trial 55 (decision 332): the insert of a transaction has no end under
// `fsyncLock`, and the app is killed. Replay held the insert to the crash,
// also when the app set a timeout of the driver, so `keep` could not hold
// the fix. Now a timeout option ends the held call as the driver ends it,
// with its error, at each level where the app can set it. The abort of
// `withTransaction` then waits as in production. A timer of the route ends
// the wait too.
void test("a crash while an insert waits replays to the crash, and a driver timeout is kept", { skip: MONGO_RS_SKIP, timeout: 900_000 }, async () => {
  assert.ok(existsSync(cli), `build the CLI first: ${cli}`);
  const fixture = "timeout-mongo.ts";
  const dir = projectWithApp(["mongodb"], "linked");
  const app = join(dir, "test", "fixtures", fixture).replaceAll("\\", "/");
  writeFileSync(join(dir, "reproit.toml"), `[app]\nstart = "node ${app}"\n${localSink}`);
  const admin = new MongoClient(server?.url ?? "");
  let { child, port } = await start(dir, journalKey, fixture);
  const requests = new AbortController();
  try {
    await admin.db("admin").command({ fsync: 1, lock: true });
    void fetch(`http://127.0.0.1:${port}/customers`, { method: "POST", signal: requests.signal }).catch(() => undefined);
    await pause(4_000);
    await killApp(child, "SIGKILL");
    ({ child, port } = await start(dir, journalKey, fixture));
  } finally {
    requests.abort();
    await admin.db("admin").command({ fsyncUnlock: 1 }).catch(() => undefined);
    await admin.close();
  }
  const folder = join(dir, ".reproit", "captures");
  const crashed = async (): Promise<{ id: string; target: { effects: { end: string; call: { sql?: string } }[] } } | undefined> => {
    for (const file of existsSync(folder) ? readdirSync(folder).filter((f) => f.endsWith(".json")) : []) {
      const capture = JSON.parse(await readCapture(join(folder, file))) as { id: string; crash?: unknown; target: { effects: { end: string; call: { sql?: string } }[] } };
      if (capture.crash) return capture;
    }
    return undefined;
  };
  const capture = await until("the crash capture", crashed).finally(() => killApp(child, "SIGKILL"));
  const pending = capture.target.effects.filter((effect) => effect.end === "missing").map((effect) => effect.call.sql);
  assert.ok(pending.some((sql) => sql?.includes('"op":"insert"')), JSON.stringify(capture.target.effects));

  const verdict = (): { verdict?: string; detail?: string; out: string } => {
    const fixed = reproit(dir, capture.id, "--no-sandbox", "--json");
    return { ...(JSON.parse(fixed.stdout || "{}") as { verdict?: string; detail?: string }), out: fixed.out };
  };
  const unchanged = verdict();
  assert.equal(unchanged.verdict, "still_fails", unchanged.out);
  assert.match(unchanged.detail ?? "", /still waited for a call with no end/);
  // As the real driver of each version ends the insert under `fsyncLock`
  // (decision 332): 503, or a wait to the crash.
  const driver = JSON.parse(readFileSync(join(dir, "node_modules", "mongodb", "package.json"), "utf8")) as { version: string };
  const csot = Number(driver.version.split(".")[0]) < 7;
  // With mongodb 7 the socket fix changes the insert, so it runs seeded on
  // the held server, which the CLI refuses as a failed store (decision 332).
  const fixes = { client: csot, both: true, db: false, collection: false, operation: false, socket: csot, route: true };
  for (const [fix, ends] of Object.entries(fixes)) {
    if (fix === "socket" && !csot) continue;
    writeFileSync(join(dir, "fixed"), fix);
    const ended = verdict();
    const why = `mongodb ${driver.version}, ${fix}: ${ended.out}`;
    if (!ends) assert.equal(ended.verdict, "still_fails", why);
    else assert.ok(ended.verdict !== "still_fails" && /status 503/.test(ended.detail ?? ""), why);
  }
  writeFileSync(join(dir, "fixed"), csot ? "client" : "route");
  const kept = reproit(dir, "keep", capture.id, "--expect", "503", "--no-sandbox");
  const held = "fixed (expected failure: status 503";
  assert.ok(kept.status === 0 && kept.out.includes(held), kept.out);
  const checked = reproit(dir, "check", "--no-sandbox");
  assert.ok(checked.status === 0 && checked.out.includes(held), checked.out);
});
