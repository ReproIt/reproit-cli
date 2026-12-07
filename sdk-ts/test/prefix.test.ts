// Regression tests for prefix replay in Node.js (step 12 trial): a target
// after a full prefix ring replays, and a prefix operation whose code changed
// no longer hides the target. Records real requests to the history fixture,
// then replays with the real CLI in the sandbox. Needs `cargo build -p
// reproit-cli` and `npm run build:native`.
import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import { existsSync, readdirSync, rmSync, writeFileSync } from "node:fs";
import { createServer } from "node:net";
import { dirname, join } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

import { localSink, readCapture } from "./keys.ts";
import { projectWithApp } from "./project.ts";

const here = dirname(fileURLToPath(import.meta.url));
const exe = process.platform === "win32" ? "reproit.exe" : "reproit";
const target = process.env.CARGO_TARGET_DIR ?? join(here, "..", "..", "target");
const cli = join(target, "debug", exe);
const STEPS = 70;

async function freePort(): Promise<number> {
  return new Promise((resolve) => {
    const server = createServer().listen(0, "127.0.0.1", () => {
      const address = server.address();
      server.close(() => resolve(typeof address === "object" && address ? address.port : 0));
    });
  });
}

async function failureCapture(dir: string): Promise<string> {
  const captures = join(dir, ".reproit", "captures");
  for (let attempt = 0; attempt < 200; attempt += 1) {
    const found = existsSync(captures) ? readdirSync(captures).find((f) => f.startsWith("f-")) : undefined;
    if (found) return found.replace(/\.json$/, "");
    await new Promise((resolve) => setTimeout(resolve, 50));
  }
  throw new Error(`no failure capture in ${captures}`);
}

async function record(dir: string): Promise<string> {
  const app = join(dir, "test", "fixtures", "history.ts");
  writeFileSync(join(dir, "reproit.toml"), `[app]\nstart = "node ${app.replaceAll("\\", "/")}"\n${localSink}`);
  const port = await freePort();
  const env = { ...process.env, PORT: String(port), REPROIT_REVISION: "abcdef0", REPROIT_MODE: "record" };
  const child = spawn(process.execPath, [app], { cwd: dir, env, stdio: "ignore" });
  try {
    // A fresh copy starts in up to 16 s on the Windows VM (decision 102).
    for (let attempt = 0; attempt < 600 && child.exitCode === null; attempt += 1) {
      try {
        await fetch(`http://127.0.0.1:${port}/step`);
        break;
      } catch {
        await new Promise((resolve) => setTimeout(resolve, 100));
      }
    }
    for (let step = 1; step < STEPS; step += 1) assert.equal((await fetch(`http://127.0.0.1:${port}/step`)).status, 200);
    assert.equal((await fetch(`http://127.0.0.1:${port}/boom`)).status, 500);
    return await failureCapture(dir);
  } finally {
    child.kill();
  }
}

function check(dir: string, id: string, variant: object | null): { verdict: string; detail: string } {
  const file = join(dir, "variant.json");
  if (variant) writeFileSync(file, JSON.stringify(variant));
  else rmSync(file, { force: true });
  const result = spawnSync(cli, ["check", "--json", id], { cwd: dir, encoding: "utf8" });
  const [verdict] = JSON.parse(result.stdout) as { verdict: string; detail: string }[];
  assert.ok(verdict, result.stderr);
  return verdict;
}

void test("prefix replay: a long history, and a prefix operation whose code changed", async () => {
  assert.ok(existsSync(cli), `build the CLI first: ${cli}`);
  // The SDK loads the app's libraries from the project, as in a real app.
  const dir = projectWithApp();
  const id = await record(dir);
  const path = join(dir, ".reproit", "captures", `${id}.json`);
  const capture = JSON.parse(await readCapture(path)) as { prefix: unknown[]; expected: { error: { error_type: string; message: string } } };
  assert.equal(capture.prefix.length, 64, "the prefix ring is full");
  // An error in the last route reaches only the final handler of Express.
  assert.equal(capture.expected.error.error_type, "Error");
  assert.match(capture.expected.error.message, /boom after 70 steps/);

  const plain = check(dir, id, null);
  assert.equal(plain.verdict, "still_fails", plain.detail);
  assert.equal(check(dir, id, { fixed: true }).verdict, "fixed");

  // Each /step now draws one more random value, which has no recording.
  // The target still runs after the prefix. A fix is not proven while the
  // prefix diverged: its state can decide it.
  const unproven = check(dir, id, { extra: true, fixed: true });
  assert.equal(unproven.verdict, "diverged", unproven.detail);
  assert.match(unproven.detail, /the target gave fixed/);
  const changed = check(dir, id, { extra: true });
  assert.equal(changed.verdict, "still_fails", changed.detail);
  assert.match(changed.detail, /a prefix operation diverged and was ended: .*GET \/step/);
  // The same replay gave still_fails, so now only the code change decides
  // (decision 254).
  const proven = check(dir, id, { extra: true, fixed: true });
  assert.equal(proven.verdict, "fixed", proven.detail);
  assert.match(proven.detail, /the same replay gave still_fails before the change/);
});
