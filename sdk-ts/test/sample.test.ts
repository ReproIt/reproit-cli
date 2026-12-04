// `[record] sample`: a request that is not sampled records nothing, a
// failure in it is still captured as incomplete, and its route then records
// in full, so the next failure there is a capture that replays. Needs
// `npm run build:native`.
import assert from "node:assert/strict";
import { type ChildProcess, spawn, spawnSync } from "node:child_process";
import { existsSync, readdirSync, readFileSync, statSync, writeFileSync } from "node:fs";
import { createServer } from "node:net";
import { dirname, join } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

import { identity, openSealed, sinkKey } from "./keys.ts";
import { projectWithApp } from "./project.ts";

const sdk = join(dirname(fileURLToPath(import.meta.url)), "..");
const target = process.env.CARGO_TARGET_DIR ?? join(sdk, "..", "target");
const cli = join(target, "debug", process.platform === "win32" ? "reproit.exe" : "reproit");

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

async function stop(child: ChildProcess): Promise<void> {
  const exited = new Promise((resolve) => child.once("exit", resolve));
  if (child.exitCode === null && child.signalCode === null && child.kill()) await exited;
}

/** Starts the fixture app in record mode in `dir` and sends `paths` in order.
 * Returns the statuses and the app's stderr. */
async function record(dir: string, framework: string, paths: string[]): Promise<{ statuses: number[]; stderr: string; child: ChildProcess }> {
  const port = await freePort();
  const env = { ...process.env, PORT: String(port), REPROIT_REVISION: "abcdef0", REPROIT_MODE: "record", REPROIT_JOURNAL_DIR: join(dir, "journal") };
  const app = join(dir, "test", "fixtures", "app.ts");
  const child = spawn(process.execPath, [app, framework], { cwd: dir, env, stdio: ["ignore", "ignore", "pipe"] });
  let stderr = "";
  child.stderr?.on("data", (chunk: Buffer) => (stderr += chunk.toString()));
  // A fresh copy starts in up to 16 s on the Windows VM (decision 102).
  for (let attempt = 0; attempt < 600 && child.exitCode === null; attempt += 1) {
    try {
      await fetch(`http://127.0.0.1:${port}/missing`);
      break;
    } catch {
      await pause(100);
    }
  }
  const statuses: number[] = [];
  for (const path of paths) statuses.push((await fetch(`http://127.0.0.1:${port}${path}`)).status);
  return { statuses, stderr, child };
}

interface Stored {
  replayability: { state: string; reason?: string };
  target: { name: string; effects: unknown[] };
}

for (const framework of ["express", "fastify"]) {
  void test(`${framework}: at sample 0.0 a failure is always captured, and the next one replays`, async () => {
    assert.ok(existsSync(cli), `build the CLI first: ${cli}`);
    const dir = projectWithApp();
    const config = `[app]\nstart = "node test/fixtures/app.ts ${framework}"\n\n[sink]\nkind = "dir"\nurl = "store"\n${sinkKey}\n[record]\nsample = 0.0\n`;
    writeFileSync(join(dir, "reproit.toml"), config);
    const run = await record(dir, framework, ["/work", "/boom", "/check", "/boom", "/work"]);
    let stored: string[] = [];
    try {
      assert.deepEqual(run.statuses, [200, 500, 200, 500, 200]);
      for (let attempt = 0; attempt < 200 && stored.length < 3; attempt += 1) {
        stored = files(join(dir, "store")).filter((path) => path.endsWith(".json"));
        await pause(50);
      }
      // Wait a little longer: a capture of a request that was not sampled
      // must not appear.
      await pause(500);
      stored = files(join(dir, "store")).filter((path) => path.endsWith(".json"));
    } finally {
      await stop(run.child);
    }
    const captures = await Promise.all(stored.map(async (path) => JSON.parse(await openSealed(readFileSync(path), identity)) as Stored));
    const summary = captures
      .map((capture) => `${capture.target.name} ${capture.replayability.state}`)
      .sort();
    assert.deepEqual(summary, ["GET /boom complete", "GET /boom incomplete", "GET /check incomplete"]);
    for (const capture of captures.filter((c) => c.replayability.state === "incomplete")) {
      assert.deepEqual(capture.target.effects, [], "a request that was not sampled records no effect");
    }

    const listed = spawnSync(cli, ["bugs", "--captures", "--json"], { cwd: dir, encoding: "utf8" });
    assert.equal(listed.status, 0, listed.stderr);
    const ids = (JSON.parse(listed.stdout) as { id: string }[]).map((row) => row.id);
    const checked = spawnSync(cli, ["check", "--json", ...ids], { cwd: dir, encoding: "utf8" });
    const verdicts = (JSON.parse(checked.stdout) as { route: string; verdict: string }[]).map((v) => `${v.route} ${v.verdict}`).sort();
    assert.deepEqual(verdicts, ["GET /boom incomplete", "GET /boom still_fails", "GET /check incomplete"], checked.stderr);
  });
}

void test("a sample outside 0.0 to 1.0 turns record mode off with a reason", async () => {
  const dir = projectWithApp();
  writeFileSync(join(dir, "reproit.toml"), `[app]\nstart = "node app.ts"\n[sink]\n${sinkKey}\n[record]\nsample = 1.5\n`);
  const run = await record(dir, "express", ["/work", "/boom"]);
  await stop(run.child);
  assert.deepEqual(run.statuses, [200, 500], "the app still serves");
  assert.match(run.stderr, /record mode is off: .*\[record\] sample must be 0\.0 to 1\.0, not 1\.5/s);
  assert.deepEqual(files(join(dir, ".reproit")), [], "nothing is captured");
});
