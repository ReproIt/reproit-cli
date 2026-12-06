// Sealed captures: record mode seals each capture to `[sink] public_key`, the
// CLI opens them only with the matching REPROIT_PRIVATE_KEY, and without a
// key record mode writes and uploads nothing. Needs `npm run build:native`.
import assert from "node:assert/strict";
import { type ChildProcess, spawn, spawnSync } from "node:child_process";
import { existsSync, readdirSync, readFileSync, statSync, writeFileSync } from "node:fs";
import { createServer } from "node:net";
import { dirname, join } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

import { generateHybridIdentity } from "age-encryption";

import { AGE_HEADER, identity, openSealed, readJournal, sinkKey } from "./keys.ts";
import { endApp, killApp, projectWithApp, tempDir } from "./project.ts";

const sdk = join(dirname(fileURLToPath(import.meta.url)), "..");
const target = process.env.CARGO_TARGET_DIR ?? join(sdk, "..", "target");
const cli = join(target, "debug", process.platform === "win32" ? "reproit.exe" : "reproit");
const SECRET = "sealed-fixture-secret";
const WARNING = "reproit: [sink] public_key is not set: captures are not uploaded or written";

async function freePort(): Promise<number> {
  return new Promise((resolve) => {
    const server = createServer().listen(0, "127.0.0.1", () => {
      const address = server.address();
      server.close(() => resolve(typeof address === "object" && address ? address.port : 0));
    });
  });
}

const pause = (ms: number): Promise<void> => new Promise((resolve) => setTimeout(resolve, ms));

function files(dir: string): string[] {
  if (!existsSync(dir)) return [];
  return readdirSync(dir).flatMap((name) => {
    const path = join(dir, name);
    return statSync(path).isDirectory() ? files(path) : [path];
  });
}

interface Run {
  child: ChildProcess;
  stderr: () => string;
}

/** Starts the Express fixture in record mode in `dir` and sends each route
 * once. */
async function record(dir: string, app: string): Promise<Run> {
  const port = await freePort();
  const env = { ...process.env, PORT: String(port), FIXTURE_SECRET: SECRET, REPROIT_REVISION: "abcdef0",
    REPROIT_MODE: "record", REPROIT_JOURNAL_DIR: join(dir, "journal") };
  // The IPC channel lets a test end the app with `endApp`.
  const child = spawn(process.execPath, [app, "express"], { cwd: dir, env, stdio: ["ignore", "ignore", "pipe", "ipc"] });
  let stderr = "";
  child.stderr?.on("data", (chunk: Buffer) => (stderr += chunk.toString()));
  let statuses: number[] = [];
  // A fresh copy starts in up to 16 s on the Windows VM (decision 102).
  for (let attempt = 0; attempt < 600 && statuses.length === 0 && child.exitCode === null; attempt += 1) {
    try {
      for (const path of ["/work", "/boom", "/check"]) statuses.push((await fetch(`http://127.0.0.1:${port}${path}`)).status);
    } catch {
      statuses = [];
      await pause(100);
    }
  }
  assert.deepEqual(statuses, [200, 500, 200], `app exit code ${child.exitCode}: ${stderr}`);
  return { child, stderr: () => stderr };
}

async function stop(child: ChildProcess): Promise<void> {
  const exited = new Promise((resolve) => child.once("exit", resolve));
  if (child.exitCode === null && child.signalCode === null && child.kill()) await exited;
}

function reproit(dir: string, args: string[], key: string | undefined): { status: number | null; stdout: string; stderr: string } {
  const env = { ...process.env };
  if (key === undefined) delete env.REPROIT_PRIVATE_KEY;
  else env.REPROIT_PRIVATE_KEY = key;
  return spawnSync(cli, args, { cwd: dir, env, encoding: "utf8" });
}

void test("a dir sink keeps sealed captures that only the private key opens", async () => {
  assert.ok(existsSync(cli), `build the CLI first: ${cli}`);
  const dir = projectWithApp();
  const app = join(dir, "test", "fixtures", "app.ts");
  const config = `[app]\nstart = "node ${app.replaceAll("\\", "/")} express"\n\n[sink]\nurl = "sealed-store"\n`;
  writeFileSync(join(dir, "reproit.toml"), config + sinkKey);
  const run = await record(dir, app);
  let stored: string[] = [];
  try {
    for (let attempt = 0; attempt < 200 && stored.length < 3; attempt += 1) {
      stored = files(join(dir, "sealed-store", "captures")).filter((path) => path.endsWith(".json"));
      await pause(50);
    }
    assert.equal(stored.length, 3, `${stored.join(" ")}: ${run.stderr()}`);
  } finally {
    await stop(run.child);
  }
  assert.ok(!existsSync(join(dir, ".reproit", "captures")), "the dir sink, not the local store, keeps the captures");
  // With REPROIT_REDACT_KEY the masks are stable, so the sink also gets the
  // subject index for `reproit remove --subject`: empty objects, no data.
  // The fixture has a subject only when a random value looks like one.
  for (const path of files(join(dir, "sealed-store", "subjects"))) {
    assert.equal(statSync(path).size, 0, `${path} is not empty`);
  }
  const opened: string[] = [];
  for (const path of stored) {
    const bytes = readFileSync(path);
    assert.ok(bytes.toString("latin1").startsWith(AGE_HEADER), `${path} is not an age file`);
    for (const plain of [SECRET, "GET /boom", "fixture boom", "fixture invariant"]) {
      assert.ok(!bytes.toString("latin1").includes(plain), `${plain} in the raw bytes of ${path}`);
    }
    opened.push(await openSealed(bytes, identity));
  }
  const routes = opened.map((text) => (JSON.parse(text) as { target: { name: string } }).target.name).sort();
  assert.deepEqual(routes, ["GET /boom", "GET /check", "GET /work"]);
  assert.ok(opened.some((text) => text.includes("fixture boom")), "the opened failure keeps its error");
  assert.ok(!opened.join("").includes(SECRET), "an environment value leaked");

  const listed = reproit(dir, ["bugs", "--captures", "--json"], identity);
  assert.equal(listed.status, 0, listed.stderr);
  const rows = JSON.parse(listed.stdout) as { id: string; route: string }[];
  assert.deepEqual(rows.map((row) => row.route).sort(), routes);
  const ids = rows.map((row) => row.id);
  const checked = reproit(dir, ["check", "--json", ...ids], identity);
  const verdicts = JSON.parse(checked.stdout) as { route: string; label: string; verdict: string; detail: string }[];
  assert.equal(verdicts.length, 3, checked.stderr);
  for (const verdict of verdicts) {
    assert.equal(verdict.verdict, verdict.label === "failure" ? "still_fails" : "same", `${verdict.route}: ${verdict.detail}`);
  }

  for (const args of [["bugs", "--captures", "--json"], ["check", "--json", ...ids]]) {
    const without = reproit(dir, args, undefined);
    assert.notEqual(without.status, 0, `${args[0]} without a key: ${without.stdout}`);
    assert.match(without.stderr, /REPROIT_PRIVATE_KEY is not set/, args[0]);
    const wrong = reproit(dir, args, await generateHybridIdentity());
    assert.notEqual(wrong.status, 0, `${args[0]} with a wrong key: ${wrong.stdout}`);
    assert.match(wrong.stderr, /cannot open it with REPROIT_PRIVATE_KEY .*The key must match \[sink\] public_key/s, args[0]);
  }
});

void test("without a public key, record mode journals but writes and uploads nothing", async () => {
  const dir = tempDir("reproit-unsealed-");
  writeFileSync(join(dir, "reproit.toml"), '[app]\nstart = "node app.ts"\n');
  const run = await record(dir, join(sdk, "test", "fixtures", "app.ts"));
  try {
    // A capture is written or spooled within milliseconds when a key is set.
    await pause(1_000);
    const left = [...files(join(dir, ".reproit")), ...files(join(dir, "journal", "spool"))];
    assert.deepEqual(left, [], "nothing is written or spooled");
    // The journal of a live app is locked: it is read after the app ends.
    await endApp(run.child);
    const journal = files(join(dir, "journal")).filter((path) => path.endsWith(".journal"))
      .map((path) => readJournal(readFileSync(path)).join("\n")).join("");
    assert.ok(journal.includes("GET /boom") && journal.includes("GET /check"), "the requests are journaled");
  } finally {
    await killApp(run.child);
  }
  const warnings = run.stderr().split("\n").filter((line) => line.includes("public_key"));
  assert.deepEqual(warnings, [WARNING]);
});
