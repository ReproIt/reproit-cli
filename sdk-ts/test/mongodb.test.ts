// The mongodb adapter against a real server (REPROIT_TEST_MONGODB_URL or
// `mongo:7` in Docker, servers.ts): record an Express app with a planted
// bug, then drive the real CLI as the README does. `check` gives
// still_fails and same, the fix gives fixed, keep keeps it, and check of the
// kept check passes. A fix that changes a query by another field than `_id`
// gives `incomplete (seeded)`. A fix that changes an update by `_id` gives
// `fixed (seeded)` (decision 228). The seeded parts are Unix only. The
// fixtures take this run's database name prefix as their second argument.
// Needs `cargo build -p reproit-cli` and `npm run build:native`.
import assert from "node:assert/strict";
import { type ChildProcess, spawn, spawnSync } from "node:child_process";
import { existsSync, readdirSync, readFileSync, writeFileSync } from "node:fs";
import { createRequire } from "node:module";
import { createServer } from "node:net";
import { dirname, join } from "node:path";
import { after, before, test } from "node:test";
import { fileURLToPath } from "node:url";

import { BSON, Binary, Decimal128, Double, Int32, Long, MaxKey, MongoClient, ObjectId, Timestamp, UUID } from "mongodb";

import { fromJson, install, toJson } from "../src/hooks/mongodb.ts";
import { localSink, readCapture } from "./keys.ts";
import { projectWithApp } from "./project.ts";
import { CLI_SEEDED_SKIP, serversMissing, startServer, type TestServer } from "./servers.ts";

const sdk = join(dirname(fileURLToPath(import.meta.url)), "..");
const target = process.env.CARGO_TARGET_DIR ?? join(sdk, "..", "target");
const cli = join(target, "debug", process.platform === "win32" ? "reproit.exe" : "reproit");
const SKIP = serversMissing("mongodb");
const pause = (ms: number): Promise<void> => new Promise((resolve) => setTimeout(resolve, ms));
let server: TestServer | undefined;
let mongoUrl = "";
let prefix = "";

interface Effect {
  kind: string;
  call: { system?: string; sql?: string; params?: unknown[] };
  result: { ok?: unknown; error?: unknown };
}
interface Capture {
  id: string;
  label: string;
  startup: { effects: Effect[] };
  target: { name: string; effects: Effect[] };
}
interface Verdict {
  id: string;
  route: string;
  label: string;
  verdict: string;
  detail: string;
  seeded: boolean;
}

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
  server = await startServer("mongodb");
  mongoUrl = server.url;
  prefix = server.scope;
}, { timeout: 900_000 });

after(() => server?.close());

/** Starts the fixture in record mode, sends each request in turn, and waits
 * for the captures. */
async function record(dir: string, app: string, requests: [string, string, unknown?][]): Promise<number[]> {
  const port = await freePort();
  const env = { ...process.env, PORT: String(port), MONGO_URL: mongoUrl, REPROIT_REVISION: "abcdef0", REPROIT_MODE: "record" };
  const child: ChildProcess = spawn(process.execPath, [app, "buggy", prefix], { cwd: dir, env, stdio: ["ignore", "ignore", "inherit"] });
  try {
    const send = async ([method, path, body]: [string, string, unknown?]): Promise<number> => {
      const init = body === undefined ? { method } : { method, body: JSON.stringify(body), headers: { "content-type": "application/json" } };
      return (await fetch(`http://127.0.0.1:${port}${path}`, init)).status;
    };
    for (let attempt = 0; attempt < 300 && child.exitCode === null; attempt += 1) {
      try {
        await send(["GET", "/ready"]);
        break;
      } catch {
        await pause(100);
      }
    }
    const statuses: number[] = [];
    for (const request of requests) statuses.push(await send(request));
    // On Windows the kill ends the app at once, so the app must store the
    // captures first: one per request and one of the probe that found it up.
    await stored(dir, requests.length + 1);
    return statuses;
  } finally {
    const exited = new Promise((resolve) => child.once("exit", resolve));
    if (child.exitCode === null && child.kill()) await exited;
  }
}

async function stored(dir: string, count: number): Promise<Capture[]> {
  const folder = join(dir, ".reproit", "captures");
  for (let attempt = 0; attempt < 600; attempt += 1) {
    const files = existsSync(folder) ? readdirSync(folder).filter((f) => f.endsWith(".json")) : [];
    if (files.length >= count) return Promise.all(files.map(async (f) => JSON.parse(await readCapture(join(folder, f))) as Capture));
    await pause(50);
  }
  const files = existsSync(folder) ? readdirSync(folder) : [];
  throw new Error(`fewer than ${count} captures in ${folder}: ${files.join(", ")}`);
}

function reproit(dir: string, ...args: string[]): { status: number | null; stdout: string; stderr: string } {
  return spawnSync(cli, args, { cwd: dir, encoding: "utf8", timeout: 600_000 });
}

function startWith(dir: string, app: string, mode: string): void {
  writeFileSync(join(dir, "reproit.toml"), `[app]\nstart = "node ${app.replaceAll("\\", "/")} ${mode} ${prefix}"\n${localSink}`);
}

void test("mongodb: record, check, fix, keep, and check again", { skip: SKIP }, async (t) => {
  assert.ok(existsSync(cli), `build the CLI first: ${cli}`);
  const dir = projectWithApp(["mongodb"]);
  const app = join(dir, "test", "fixtures", "shop-mongo.ts");
  startWith(dir, app, "buggy");
  const requests: [string, string, unknown?][] = [
    ["GET", "/total/ann"], ["GET", "/total/bob"], ["GET", "/kinds"], ["POST", "/orders", { customer: "zed" }],
    ["POST", "/writes", {}], ["GET", "/duplicate"], ["GET", "/bad-stage"], ["GET", "/user?email=carol.moss@corpmail.io"],
  ];
  assert.deepEqual(await record(dir, app, requests), [500, 200, 200, 200, 200, 409, 400, 200]);
  // One more: the request that found the app up (a 404).
  const captures = await stored(dir, requests.length + 1);
  const text = JSON.stringify(captures);
  assert.ok(!text.includes("hunter2-secret"), "a password in a document leaked");
  assert.ok(!text.includes("carol.moss@corpmail.io"), "an email in a filter or document leaked");
  const calls = captures.flatMap((c) => [...c.startup.effects, ...c.target.effects]).filter((e) => e.call.system === "mongodb");
  const ops = new Set(calls.map((e) => (JSON.parse(e.call.sql ?? "{}") as { op: string }).op));
  for (const op of ["find", "getMore", "insert", "update", "delete", "aggregate", "findAndModify"]) assert.ok(ops.has(op), `no ${op}: ${[...ops].join(" ")}`);
  const failure = captures.find((c) => c.label === "failure");
  assert.ok(failure, "no failure capture");
  assert.equal(failure.target.name, "GET /total/:customer");

  const checked = reproit(dir, "check", "--json", ...captures.map((c) => c.id));
  const verdicts = JSON.parse(checked.stdout) as Verdict[];
  for (const verdict of verdicts) {
    const want = verdict.label === "failure" ? "still_fails" : "same";
    assert.equal(verdict.verdict, want, `${verdict.route}: ${verdict.detail}`);
  }
  assert.equal(verdicts.length, requests.length + 1, checked.stderr);

  // A fix that changes the query by another field than _id: the seeded
  // MongoDB can hold orders that the capture never read.
  await t.test("a changed query by another field than _id is incomplete (seeded)", { skip: CLI_SEEDED_SKIP }, () => {
    startWith(dir, app, "refiltered");
    const changed = JSON.parse(reproit(dir, "check", "--json", failure.id).stdout) as Verdict[];
    assert.equal(changed[0]?.verdict, "incomplete", changed[0]?.detail);
    assert.equal(changed[0]?.seeded, true);
    assert.match(changed[0]?.detail ?? "", new RegExp(`can read documents of ${prefix}shop\\.orders that the capture never read`));
    const fixChanged = reproit(dir, "fix", failure.id);
    assert.match(fixChanged.stdout, /incomplete \(seeded\)/, fixChanged.stdout + fixChanged.stderr);
  });

  startWith(dir, app, "fixed");
  const fixed = reproit(dir, "fix", failure.id);
  assert.match(fixed.stdout, new RegExp(`^${failure.id} fixed`), fixed.stdout + fixed.stderr);
  const kept = reproit(dir, "keep", failure.id);
  assert.equal(kept.status, 0, kept.stdout + kept.stderr);
  const keptText = readFileSync(join(dir, "reproit", "kept", `${failure.id}.json`), "utf8");
  assert.ok(!keptText.includes("hunter2-secret") && !keptText.includes("carol.moss@corpmail.io"));
  const final = reproit(dir, "check");
  assert.equal(final.status, 0, final.stdout + final.stderr);
  assert.match(final.stdout, /fixed/);
});

// Decision 228: seeded replay of MongoDB. The items come from outside the
// app, so seeded replay must write them from the documents that the capture
// read: a full find with a getMore, and finds by _id. The fix changes the
// update, so strict replay cannot prove it. Before the fix the seeded check
// fails again. After it, the fix is `fixed (seeded)`, keep keeps it, and
// check of the kept check passes.
void test("mongodb: seeded replay proves a fix that changes an update", { skip: SKIP }, async (t) => {
  assert.ok(existsSync(cli), `build the CLI first: ${cli}`);
  const dir = projectWithApp(["mongodb"]);
  const app = join(dir, "test", "fixtures", "inventory-mongo.ts");
  startWith(dir, app, "buggy");
  const id = "65a1b2c3d4e5f6a7b8c9d0e2";
  const client = new MongoClient(mongoUrl, { serverSelectionTimeoutMS: 30_000 });
  try {
    await client.db(`${prefix}inventory`).collection("items").insertMany([
      { _id: new ObjectId(id), sku: "MUG-1", stock: 5 },
      { _id: new ObjectId("65a1b2c3d4e5f6a7b8c9d0e3"), sku: "CUP-2", stock: 3 },
      { _id: new ObjectId("65a1b2c3d4e5f6a7b8c9d0e4"), sku: "PEN-3", stock: 9 },
    ]);
  } finally {
    await client.close();
  }
  const statuses = await record(dir, app, [["GET", "/items"], ["POST", `/reserve/${id}`, { quantity: 2 }]]);
  assert.deepEqual(statuses, [200, 500]);
  const captures = await stored(dir, 3);
  const failure = captures.find((c) => c.label === "failure");
  assert.ok(failure, "no failure capture");
  await t.test("the seeded check fails before the fix and proves the fix", { skip: CLI_SEEDED_SKIP }, () => {
    const run = (...args: string[]): { status: number | null; out: string } => {
      const result = reproit(dir, ...args);
      return { status: result.status, out: result.stdout + result.stderr };
    };
    const before = run("check", "--seeded", failure.id);
    assert.match(before.out, /still_fails \(seeded\)/, before.out);

    startWith(dir, app, "fixed");
    const [fixed] = JSON.parse(reproit(dir, "check", "--json", failure.id).stdout || "[]") as Verdict[];
    assert.equal(fixed?.verdict, "fixed", fixed?.detail);
    assert.equal(fixed.seeded, true);
    const kept = run("keep", failure.id);
    assert.equal(kept.status, 0, kept.out);
    assert.match(kept.out, /fixed \(seeded\)/);
    const checked = run("check");
    assert.equal(checked.status, 0, checked.out);
    assert.match(checked.out, /fixed \(seeded\)/);
  });
});

// The value form needs the driver's BSON classes, which install finds. The
// round trip runs in a child process, so this process is not hooked twice.
install(createRequire(import.meta.url));

void test("mongodb values: each BSON type comes back with the same bytes and class", () => {
  const doc = {
    zebra: 1, id: new ObjectId("65a1b2c3d4e5f6a7b8c9d0e1"), when: new Date(Date.UTC(2024, 0, 2, 3, 4, 5, 6)),
    early: new Date(-86_400_000), late: new Date(253_402_300_800_000), amount: Decimal128.fromString("19.990"),
    big: Long.fromString("9007199254740993"), bytes: new Binary(Buffer.from("bytes"), 0), uuid: new UUID(),
    ts: new Timestamp({ t: 1_700_000_000, i: 3 }), pattern: /ab+c/i, int: new Int32(-7), whole: new Double(3),
    zero: new Double(-0), nan: new Double(Number.NaN), half: 0.5, max: new MaxKey(), nothing: null,
    list: [1, "two", { b: 2, a: 1 }], "\u{1F600}": "emoji key",
  };
  const json = toJson(doc);
  const text = JSON.stringify(json);
  assert.match(text, /"when":\{"\$date":"2024-01-02T03:04:05.006Z"\}/);
  assert.match(text, /"int":-7,/);
  assert.deepEqual(JSON.parse(text), json, "the form is plain JSON");
  const again = BSON.serialize(fromJson(JSON.parse(text)) as object);
  assert.deepEqual(Buffer.from(again), Buffer.from(BSON.serialize(doc)));
  const back = BSON.deserialize(again, { promoteValues: false }) as Record<string, { constructor: { name: string } }>;
  assert.equal(back.amount?.constructor.name, "Decimal128");
  assert.equal(back.big?.constructor.name, "Long");
});

void test("mongodb values: a masked cursor id is a Long that does not end the cursor", () => {
  const id = fromJson({ $numberLong: "redacted-0123456789abcdef0123456789abcdef" });
  assert.ok(id instanceof Long && !id.isZero(), String(id));
  assert.equal(fromJson({ $date: "redacted-0123456789abcdef0123456789abcdef" }), "redacted-0123456789abcdef0123456789abcdef");
});
