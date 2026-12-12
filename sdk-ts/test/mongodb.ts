// The mongodb adapter against a real server (REPROIT_TEST_MONGODB_URL or
// `mongo:7` in Docker, servers.ts): record an Express app with a planted
// bug, then drive the real CLI as the README does. `check` gives
// still_fails and same, the fix gives fixed, keep keeps it, and check of the
// kept check passes. A fix that changes a query by another field than `_id`
// gives `incomplete (seeded)`. A fix that changes an update by `_id` gives
// `fixed (seeded)` (decision 228). A changed read by another field takes
// the documents that it returns as an answer (decision 268). The seeded
// parts are Unix only. The fixtures take this run's database name prefix
// as their second argument.
// A memory pressure capture cut after a transaction replays to its cut
// (decision 333), also with mongodb 6 in the compat run.
// Needs `cargo build -p reproit-cli` and `npm run build:native`.
import assert from "node:assert/strict";
import { type ChildProcess, spawn, spawnSync } from "node:child_process";
import { randomBytes } from "node:crypto";
import { existsSync, mkdirSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { createRequire } from "node:module";
import { createServer as createHttpServer } from "node:http";
import { dirname, join } from "node:path";
import { after, before } from "node:test";
import { fileURLToPath } from "node:url";

import { BSON, Binary, Decimal128, Double, Int32, Long, MaxKey, MongoClient, ObjectId, Timestamp, UUID } from "mongodb";

import { fromJson, install, toJson } from "../src/hooks/mongodb.ts";
import { localSink, readCapture } from "./keys.ts";
import { testsInParts } from "./part.ts";
import { appPort } from "./port.ts";
import { killApp, projectWithApp } from "./project.ts";
import { MONGO_RS_SKIP, serversMissing, startMongoReplicaSet, startServer, type TestServer } from "./servers.ts";
import { shellQuoted, shellWords } from "./shell.ts";

// The parts run at the same time (part.ts). Each pattern holds about as much time as
// the other parts on the Windows VM.
const test = testsInParts([/session pool/, /BSON types/, /changed read|unique index/]);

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
  prefix: unknown[];
  target: { name: string; input: unknown; effects: Effect[] };
}
interface Verdict {
  id: string;
  route: string;
  label: string;
  verdict: string;
  detail: string;
  seeded: boolean;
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
async function record(
  dir: string, app: string, requests: [string, string, unknown?][], extra: Record<string, string> = {}, count = requests.length + 1,
): Promise<number[]> {
  const listen = appPort(dir);
  const env = { ...process.env, ...extra, ...listen.env, MONGO_URL: mongoUrl, REPROIT_REVISION: "abcdef0", REPROIT_MODE: "record" };
  const child: ChildProcess = spawn(process.execPath, [app, "buggy", prefix], { cwd: dir, env, stdio: ["ignore", "ignore", "inherit"] });
  try {
    const port = await listen.port(child);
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
    // captures first: by default one per request and one of the probe.
    await stored(dir, count);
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
  await t.test("a changed query by another field than _id is incomplete (seeded)", () => {
    startWith(dir, app, "refiltered");
    const changed = JSON.parse(reproit(dir, "check", "--json", failure.id).stdout) as Verdict[];
    assert.equal(changed[0]?.verdict, "incomplete", changed[0]?.detail);
    assert.equal(changed[0]?.seeded, true);
    assert.match(changed[0]?.detail ?? "", new RegExp(`can read documents of ${prefix}shop\\.orders that the capture never read`));
    const fixChanged = reproit(dir, failure.id);
    assert.match(fixChanged.stdout, /incomplete \(seeded\)/, fixChanged.stdout + fixChanged.stderr);
  });

  startWith(dir, app, "fixed");
  const fixed = reproit(dir, failure.id);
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
  await t.test("the seeded check fails before the fix and proves the fix", () => {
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

// Adoption trial 23 (decision 251). A long-running process served many
// requests, each with an explicit session. Its failure replayed with
// `random length differs`: in replay the driver's empty session pool drew a
// new session ID, which the recorded request had taken from the pool. Then
// a fix that changed the read reached ENRICH_URL and the enrichment call,
// which the failed request never reached, and gave `diverged (seeded)`.
void test("mongodb: a session pool and a new env read on the fixed path", { skip: SKIP, timeout: 900_000 }, async (t) => {
  assert.ok(existsSync(cli), `build the CLI first: ${cli}`);
  const enrich = createHttpServer((_req, res) => res.setHeader("content-type", "application/json").end('{"tier":"standard"}'));
  await new Promise<void>((resolve) => enrich.listen(0, "127.0.0.1", resolve));
  const address = enrich.address();
  const url = `http://127.0.0.1:${typeof address === "object" && address ? address.port : 0}/enrich`;
  const post = (name: string): [string, string, unknown] => ["POST", "/customers", { name }];
  const project = async (requests: [string, string, unknown?][], statuses: number[], count: number): Promise<{ dir: string; app: string; failure: Capture }> => {
    const dir = projectWithApp(["mongodb"]);
    const app = join(dir, "test", "fixtures", "customers-mongo.ts");
    startWith(dir, app, "buggy");
    assert.deepEqual(await record(dir, app, requests, { ENRICH_URL: url }, count), statuses);
    const failure = (await stored(dir, count)).find((c) => c.label === "failure");
    assert.ok(failure, "no failure capture");
    return { dir, app, failure };
  };
  type Stopped = Verdict & { stopped_at?: { kind: string; call_key: string } };
  const run = (dir: string, ...args: string[]): { out: string; verdict?: Stopped } => {
    const result = reproit(dir, ...args);
    const out = result.stdout + result.stderr;
    const json = args.includes("--json") ? (JSON.parse(result.stdout || "[]") as Stopped | Stopped[]) : undefined;
    return { out, verdict: Array.isArray(json) ? json[0] : json };
  };
  const stop = (dir: string, ...args: string[]): NonNullable<Stopped["stopped_at"]> => {
    const { out, verdict } = run(dir, "--json", ...args);
    assert.equal(verdict?.verdict, "diverged", out);
    assert.ok(verdict.stopped_at, out);
    return verdict.stopped_at;
  };
  try {
    // Upper-case names match the buggy filter. The ring holds 64
    // operations, so the prefix of the failure has no request that found
    // the session pool empty.
    const many = Array.from({ length: 70 }, (_, i) => post(`C${String(i).padStart(2, "0")}`));
    const long = await project([...many, post("bob")], [...Array<number>(70).fill(201), 500], 3);
    assert.equal(long.failure.prefix.length, 64);
    const first = await project([post("ann")], [500], 2);
    const answer = join(first.dir, "enrichment.json");
    const reply = { ok: { status: 200, headers: [], body: { encoding: "json", value: { tier: "standard" } } } };
    writeFileSync(answer, JSON.stringify(reply));

    await t.test("replay of the unchanged app gives the recorded failure", () => {
      const { out, verdict } = run(long.dir, "check", "--json", long.failure.id);
      assert.equal(verdict?.verdict, "still_fails", out);
    });

    await t.test("the fixed read is proven with the env value of the process and answers", () => {
      const seeded = run(long.dir, "check", "--seeded", long.failure.id);
      assert.match(seeded.out, /still_fails \(seeded\)/, seeded.out);
      // The process read ENRICH_URL in earlier requests, so only the new
      // enrichment call needs an answer.
      startWith(long.dir, long.app, "fixed");
      const call = stop(long.dir, long.failure.id);
      assert.equal(call.kind, "http");
      const fixed = run(long.dir, long.failure.id, "--answer", call.call_key, answer);
      assert.match(fixed.out, /fixed \(seeded, 1 answered call: POST (http:\/\/)?127\.0\.0\.1:\d+\/enrich/, fixed.out);
      // The first request of a process came before any read of ENRICH_URL:
      // the CLI asks for its value, then for the enrichment call. As a user
      // does, replay the bug on the code that has it first: a fix stands
      // only after a replay of the same capture still failed (decision 259).
      const bug = run(first.dir, "--json", first.failure.id);
      assert.equal(bug.verdict?.verdict, "still_fails", bug.out);
      startWith(first.dir, first.app, "fixed");
      const shown = run(first.dir, first.failure.id);
      assert.match(shown.out, /diverged \(seeded\): env ENRICH_URL/, shown.out);
      assert.match(shown.out, /an env answer must be \{"ok": \{"value": "<text>"\}\}/, shown.out);
      assert.match(shown.out, /filter\._id: recorded absent/, shown.out);
      const env = stop(first.dir, first.failure.id);
      assert.equal(env.kind, "env");
      const value = join(first.dir, "url.json");
      writeFileSync(value, JSON.stringify({ ok: { value: url } }));
      const http = stop(first.dir, first.failure.id, "--answer", env.call_key, value);
      assert.equal(http.kind, "http");
      const both = run(first.dir, first.failure.id, "--answer", env.call_key, value, "--answer", http.call_key, answer);
      assert.match(both.out, /fixed \(seeded, 2 answered calls/, both.out);
    });
  } finally {
    enrich.close();
  }
});

// Adoption trial 26 (decision 268). The fix changes a lookup from a wrong
// field to `email`. The capture read no document, so seeded replay cannot
// prove the new read from it. It asks for the documents that the read
// returns, as for a SQL read, and the answer proves the fix.
void test("mongodb: a changed read takes documents as an answer", { skip: SKIP, timeout: 900_000 }, async (t) => {
  assert.ok(existsSync(cli), `build the CLI first: ${cli}`);
  const dir = projectWithApp(["mongodb"]);
  const app = join(dir, "test", "fixtures", "lookup-mongo.ts");
  startWith(dir, app, "buggy");
  const id = "65a1b2c3d4e5f6a7b8c9d0f1";
  const client = new MongoClient(mongoUrl, { serverSelectionTimeoutMS: 30_000 });
  try {
    await client.db(`${prefix}service`).collection("customers").insertOne({ _id: new ObjectId(id), email: "ann@example.com", plan: "pro" });
  } finally {
    await client.close();
  }
  assert.deepEqual(await record(dir, app, [["GET", "/customers/by-email/ann@example.com"]]), [500]);
  const failure = (await stored(dir, 2)).find((c) => c.label === "failure");
  assert.ok(failure, "no failure capture");
  await t.test("the old code still fails, and the fix takes an answer", () => {
    type Stopped = Verdict & { stopped_at?: { target: string; call_key: string; command: string | null; answer: string } };
    const run = (...args: string[]): { status: number | null; out: string } => {
      const result = reproit(dir, ...args);
      return { status: result.status, out: result.stdout + result.stderr };
    };
    const bug = JSON.parse(reproit(dir, "--json", failure.id).stdout || "{}") as Stopped;
    assert.equal(bug.verdict, "still_fails", bug.detail);

    startWith(dir, app, "fixed");
    const shown = run(failure.id);
    assert.match(shown.out, /incomplete \(seeded\)/, shown.out);
    const stopped = (JSON.parse(reproit(dir, "--json", failure.id).stdout || "{}") as Stopped).stopped_at;
    assert.ok(stopped?.command, shown.out);
    assert.ok(shown.out.includes(`answer it: reproit ${failure.id} --answer ${stopped.call_key} <file>`), shown.out);
    assert.match(stopped.answer, /a MongoDB answer must be/);
    // The user copies the masked email from the filter that replay sent.
    const email = /"email":"(redacted-[0-9a-f]+@redacted\.invalid)"/.exec(stopped.target)?.[1];
    assert.ok(email, stopped.target);
    const answer = join(dir, "customer.json");
    writeFileSync(answer, JSON.stringify({ ok: { documents: [{ _id: { $oid: id }, email, plan: "pro" }] } }));
    const answered = ["--answer", stopped.call_key, answer];
    const fixed = run(failure.id, ...answered);
    assert.match(fixed.out, /fixed \(seeded, 1 answered call/, fixed.out);
    const kept = run("keep", failure.id, ...answered);
    assert.equal(kept.status, 0, kept.out);
    const checked = run("check");
    assert.equal(checked.status, 0, checked.out);
    assert.match(checked.out, /fixed \(seeded, 1 answered call/, checked.out);
  });
});

// Adoption trials 26 and 30 (decision 293). A fix changes a read after an
// insert from `_id` to `email`. With a unique index on `email`, which the
// app's startup makes, the read finds at most the document that the capture
// made, so the fix is `fixed (seeded)`. With no index the read can find
// documents that the capture never saw: it stops, writes the document that
// it found as an answer file, and prints the command that uses it.
void test("mongodb: a read by a unique index is proven, and another read takes the documents it found", { skip: SKIP, timeout: 900_000 }, async (t) => {
  assert.ok(existsSync(cli), `build the CLI first: ${cli}`);
  const dir = projectWithApp(["mongodb"]);
  const app = join(dir, "test", "fixtures", "signup-mongo.ts");
  startWith(dir, app, "buggy");
  // The unique signup first, so it is in the prefix of the plain one.
  const signup = (kind: string): [string, string, unknown] => ["POST", `/signup/${kind}`, { name: "Ann Lee", email: `ann.${kind}@example.com` }];
  assert.deepEqual(await record(dir, app, [signup("unique"), signup("plain")]), [500, 500]);
  const failures = (await stored(dir, 3)).filter((c) => c.label === "failure");
  const of = (kind: string): string => failures.find((c) => JSON.stringify(c.target.input).includes(`/signup/${kind}`))?.id ?? "";
  const [unique, plain] = [of("unique"), of("plain")];
  assert.ok(unique && plain, "each signup made a failure capture");
  await t.test("the unique read is fixed, and the plain read is fixed with the answer that it found", () => {
    const run = (...args: string[]): { status: number | null; out: string } => {
      const result = reproit(dir, ...args);
      return { status: result.status, out: result.stdout + result.stderr };
    };
    for (const id of [unique, plain]) assert.match(run(id).out, /still_fails/);
    startWith(dir, app, "fixed");
    const proven = run(unique);
    assert.match(proven.out, /fixed \(seeded\)/, proven.out);
    assert.ok(!proven.out.includes("answered"), proven.out);
    type Stopped = Verdict & { stopped_at?: { call_key: string; command: string | null; answer: string } };
    const stopped = JSON.parse(reproit(dir, "--json", plain).stdout || "{}") as Stopped;
    assert.equal(stopped.verdict, "incomplete", JSON.stringify(stopped));
    const stop = stopped.stopped_at;
    const file = join(dir, ".reproit", "answers", plain, `${(stop?.call_key ?? "").replace(":", "-")}.json`);
    assert.ok(stop?.command, JSON.stringify(stopped));
    assert.ok(stop.command.endsWith(` --answer ${stop.call_key} ${shellQuoted(file)}`), stop.command);
    assert.match(stop.answer, /holds 1 document of \S*signup\.signup_plain: the document that the capture saw and that matches this read\. Production may have had more/);
    const answer = JSON.parse(readFileSync(file, "utf8")) as { ok: { documents: { email: string }[] } };
    assert.equal(answer.ok.documents.length, 1, JSON.stringify(answer));
    assert.match(answer.ok.documents[0]?.email ?? "", /^redacted-[0-9a-f]+@redacted\.invalid$/);
    const fixed = run(...shellWords(stop.command).slice(1));
    assert.match(fixed.out, /fixed \(seeded, 1 answered call/, fixed.out);
    const kept = run("keep", plain, "--answer", stop.call_key, file);
    assert.equal(kept.status, 0, kept.out);
    const checked = run("check", plain);
    assert.equal(checked.status, 0, checked.out);
    assert.match(checked.out, /fixed \(seeded, 1 answered call/, checked.out);
  });
});

// Adoption trial 41 (decision 311). MongoDB stores `_id` as an ObjectId. A
// fix that drops the wrong predicate but filters `_id` by the id as a string
// still finds no customer in production. The user answered its read with the
// customer as the app's JSON shows it, with a string `_id`, and seeded replay
// said fixed. The capture filtered `_id` by an ObjectId, so that answer is
// refused, and the answer with the ObjectId leaves the string filter
// unproven. The fix that filters by the ObjectId is fixed with that answer.
void test("mongodb: an answer must keep the BSON types that the capture holds", { skip: SKIP, timeout: 900_000 }, async (t) => {
  assert.ok(existsSync(cli), `build the CLI first: ${cli}`);
  const dir = projectWithApp(["mongodb"]);
  const app = join(dir, "test", "fixtures", "customer-id-mongo.ts");
  startWith(dir, app, "buggy");
  const id = "65a1b2c3d4e5f6a7b8c9d0f2";
  const client = new MongoClient(mongoUrl, { serverSelectionTimeoutMS: 30_000 });
  try {
    await client.db(`${prefix}crm`).collection("customers").insertOne({ _id: new ObjectId(id), name: "Ann" });
  } finally {
    await client.close();
  }
  assert.deepEqual(await record(dir, app, [["GET", `/customers/${id}`]]), [500]);
  const failure = (await stored(dir, 2)).find((c) => c.label === "failure");
  assert.ok(failure, "no failure capture");
  await t.test("the string filter is not fixed, and the ObjectId filter is", () => {
    type Stopped = Verdict & { stopped_at?: { call_key: string } };
    const run = (...args: string[]): { status: number | null; out: string } => {
      const result = reproit(dir, ...args);
      return { status: result.status, out: result.stdout + result.stderr };
    };
    const stop = (): string => {
      const stopped = JSON.parse(reproit(dir, "--json", failure.id).stdout || "{}") as Stopped;
      assert.equal(stopped.verdict, "incomplete", JSON.stringify(stopped));
      return stopped.stopped_at?.call_key ?? "";
    };
    const file = (name: string, _id: unknown): string => {
      const path = join(dir, `${name}.json`);
      writeFileSync(path, JSON.stringify({ ok: { documents: [{ _id, name: "Ann" }] } }));
      return path;
    };
    const [text, typed] = [file("as-json", id), file("as-bson", { $oid: id })];
    assert.match(run(failure.id).out, /still_fails/);

    startWith(dir, app, "string");
    const key = stop();
    const refused = run(failure.id, "--answer", key, text);
    assert.notEqual(refused.status, 0, refused.out);
    assert.doesNotMatch(refused.out, /fixed/, refused.out);
    assert.match(refused.out, /_id is a string, but the capture holds it as an ObjectId/, refused.out);
    const unproven = run(failure.id, "--answer", key, typed);
    assert.match(unproven.out, /incomplete \(seeded.*lacks a document of its answer/s, unproven.out);

    startWith(dir, app, "fixed");
    const answered = ["--answer", stop(), typed];
    assert.match(run(failure.id, ...answered).out, /fixed \(seeded, 1 answered call/);
    const kept = run("keep", failure.id, ...answered);
    assert.equal(kept.status, 0, kept.out);
    const checked = run("check");
    assert.equal(checked.status, 0, checked.out);
    assert.match(checked.out, /fixed \(seeded, 1 answered call/, checked.out);
  });
});

// Trial 55 (decision 333): with mongodb 6, the driver starts a transaction
// when it sends the first command. Replay sent none, so the driver skipped
// the recorded `commitTransaction`, and the partner call after the cut
// diverged as unrecorded. The request waits after the commit while `hold`
// exists, and a memory pressure report cuts it there.
void test("mongodb: a memory pressure capture cut after a transaction replays to its cut", { skip: MONGO_RS_SKIP, timeout: 900_000 }, async () => {
  assert.ok(existsSync(cli), `build the CLI first: ${cli}`);
  // Random, so two runs on one shared replica set do not share it.
  const db = `held_${randomBytes(4).toString("hex")}`;
  const replicaSet = await startMongoReplicaSet([db]);
  const dir = projectWithApp(["mongodb"]);
  const app = join(dir, "test", "fixtures", "held-mongo.ts").replaceAll("\\", "/");
  writeFileSync(join(dir, "reproit.toml"), `[app]\nstart = "node ${app}"\n${localSink}`);
  const group = join(dir, "cgroup");
  mkdirSync(group);
  const limit = 512 * 1024 * 1024;
  writeFileSync(join(group, "memory.max"), `${limit}\n`);
  writeFileSync(join(group, "memory.current"), "0\n");
  writeFileSync(join(dir, "hold"), "");
  const listen = appPort(dir);
  const env = { ...process.env, ...listen.env, REPROIT_REVISION: "abcdef0", REPROIT_MODE: "record", REPROIT_MEMORY_CGROUP: group,
    MONGO_URL: replicaSet.url, MONGO_DB: db, PARTNER_URL: "http://127.0.0.1:9" };
  const child = spawn(process.execPath, [app], { cwd: dir, env, stdio: ["ignore", "ignore", "inherit"] });
  const client = new MongoClient(replicaSet.url);
  const requests = new AbortController();
  let id = "";
  try {
    const port = await listen.port(child);
    for (let attempt = 0; !(await fetch(`http://127.0.0.1:${port}/ready`).catch(() => null))?.ok; attempt += 1) {
      assert.ok(attempt < 300, "the app does not serve");
      await pause(100);
    }
    const body = JSON.stringify({ name: "Ann" });
    void fetch(`http://127.0.0.1:${port}/customers`, { method: "POST", body, headers: { "content-type": "application/json" }, signal: requests.signal })
      .catch(() => undefined);
    for (let attempt = 0; (await client.db(db).collection("customers").countDocuments()) === 0; attempt += 1) {
      assert.ok(attempt < 300, "the transaction did not commit");
      await pause(100);
    }
    writeFileSync(join(group, "memory.current"), `${limit - 1024}\n`);
    for (let attempt = 0; !id; attempt += 1) {
      assert.ok(attempt < 300, "no memory pressure capture");
      await pause(100);
      const captures = (await stored(dir, 1)) as (Capture & { crash?: unknown })[];
      id = captures.find((capture) => capture.crash)?.id ?? "";
    }
  } finally {
    requests.abort();
    await killApp(child, "SIGKILL");
    await client.close();
    await replicaSet.close();
  }
  rmSync(join(dir, "hold"));
  const fixed = reproit(dir, id, "--no-sandbox", "--json");
  const found = JSON.parse(fixed.stdout || "{}") as Partial<Verdict>;
  assert.equal(found.verdict, "still_fails", fixed.stdout + fixed.stderr);
  assert.match(found.detail ?? "", /the recording ends before env PARTNER_URL/);
  writeFileSync(join(dir, "fixed"), "");
  const kept = reproit(dir, "keep", id, "--expect", "503", "--no-sandbox");
  assert.ok(kept.status === 0 && kept.stdout.includes("fixed (expected failure: status 503"), kept.stdout + kept.stderr);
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
