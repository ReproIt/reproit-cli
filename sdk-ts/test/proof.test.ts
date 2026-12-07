// Trial 22 (decision 252) in Node.js: a failure is `fixed` only after a
// replay of the same capture gave `still_fails`. The planted bug logs an
// error for a masked name, so replay takes the other path, and answers for
// its calls must not give `fixed`. Each failure kind still fails with
// answers until the fix. Needs `cargo build -p reproit-cli` and
// `npm run build:native`.
import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import { copyFileSync, existsSync, mkdirSync, readdirSync, readFileSync, renameSync, writeFileSync } from "node:fs";
import { createServer } from "node:net";
import { dirname, join } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

import { localSink, readCapture } from "./keys.ts";
import { killApp, projectWithApp } from "./project.ts";

const sdk = join(dirname(fileURLToPath(import.meta.url)), "..");
const exe = process.platform === "win32" ? "reproit.exe" : "reproit";
const cli = join(process.env.CARGO_TARGET_DIR ?? join(sdk, "..", "target"), "debug", exe);
/** The most calls that one replay stops at in this test. */
const MAX_ANSWERS = 4;

interface Report {
  verdict: string;
  detail: string;
  stopped_at: { call_key: string } | null;
}

/** The fixture project with the SDK moved to `sdk/` and the app in `app/`.
 * The SDK counts each file under its parent folder as its own, so an error
 * log from `test/fixtures` would not be app code. */
function projectWithAppCode(): string {
  const dir = projectWithApp();
  mkdirSync(join(dir, "sdk"));
  for (const part of ["src", "native"]) renameSync(join(dir, part), join(dir, "sdk", part));
  copyFileSync(join(dir, "package.json"), join(dir, "sdk", "package.json"));
  mkdirSync(join(dir, "app"));
  const source = readFileSync(join(dir, "test", "fixtures", "notify.ts"), "utf8");
  writeFileSync(join(dir, "app", "notify.ts"), source.replaceAll("../../src/", "../sdk/src/"));
  return dir;
}

async function freePort(): Promise<number> {
  return new Promise((resolve) => {
    const server = createServer().listen(0, "127.0.0.1", () => {
      const address = server.address();
      server.close(() => resolve(typeof address === "object" && address ? address.port : 0));
    });
  });
}

/** Records one failure for each POST, and returns their IDs by route. */
async function recorded(dir: string, posts: [string, unknown][]): Promise<Map<string, string>> {
  const app = join(dir, "app", "notify.ts");
  writeFileSync(join(dir, "reproit.toml"), `[app]\nstart = "node ${app.replaceAll("\\", "/")}"\n${localSink}`);
  const port = await freePort();
  const env = { ...process.env, PORT: String(port), REPROIT_REVISION: "abcdef0", REPROIT_MODE: "record" };
  const child = spawn(process.execPath, [app], { cwd: dir, env, stdio: ["ignore", "ignore", "inherit"] });
  try {
    for (const [path, body] of posts) {
      const deadline = performance.now() + 60_000;
      for (;;) {
        try {
          await fetch(`http://127.0.0.1:${port}${path}`, { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify(body) });
          break;
        } catch (error) {
          if (performance.now() > deadline || child.exitCode !== null) throw error;
          await new Promise((resolve) => setTimeout(resolve, 100));
        }
      }
    }
    const captures = join(dir, ".reproit", "captures");
    for (let attempt = 0; attempt < 200; attempt += 1) {
      const files = existsSync(captures) ? readdirSync(captures).filter((f) => f.endsWith(".json")) : [];
      if (files.length >= posts.length) {
        const ids = new Map<string, string>();
        for (const file of files) {
          const capture = JSON.parse(await readCapture(join(captures, file))) as { id: string; label: string; target: { name: string } };
          if (capture.label === "failure") ids.set(capture.target.name, capture.id);
        }
        if (ids.size === posts.length) return ids;
      }
      await new Promise((resolve) => setTimeout(resolve, 50));
    }
    throw new Error(`fewer than ${posts.length} failure captures in ${captures}`);
  } finally {
    await killApp(child);
  }
}

function fix(dir: string, id: string, answers: string[] = []): Report {
  const result = spawnSync(cli, ["--json", "fix", id, ...answers], { cwd: dir, encoding: "utf8" });
  assert.equal(result.status, 0, result.stderr);
  return JSON.parse(result.stdout) as Report;
}

/** The `--answer` flags for each call where `fix` of `id` stopped, with an
 * http answer of 200. A prefix operation can stop replay first. */
function answer(dir: string, id: string): string[] {
  const answers: string[] = [];
  for (let count = 0; count < MAX_ANSWERS; count += 1) {
    const report = fix(dir, id, answers);
    if (report.verdict !== "diverged") {
      assert.ok(answers.length > 0, `replay did not stop: ${JSON.stringify(report)}`);
      return answers;
    }
    const key = report.stopped_at?.call_key ?? "";
    const file = join(dir, `${key.slice(7, 19)}.json`);
    writeFileSync(file, JSON.stringify({ ok: { status: 200, headers: [], body: { encoding: "empty" } } }));
    answers.push("--answer", key, file);
  }
  throw new Error(`replay of ${id} still stops after ${MAX_ANSWERS} answers`);
}

void test("an answered path that production never took is not fixed", async () => {
  assert.ok(existsSync(cli), `build the CLI first: ${cli}`);
  const dir = projectWithAppCode();
  const ids = await recorded(dir, [["/customers", { name: "log-bug", email: "a@example.test", address: "1 Error Road" }]]);
  const id = ids.get("POST /customers") ?? "";
  const answers = answer(dir, id);
  const report = fix(dir, id, answers);
  assert.equal(report.verdict, "incomplete", report.detail);
  assert.match(report.detail, /never gave still_fails/);
  const kept = spawnSync(cli, ["keep", id, ...answers], { cwd: dir, encoding: "utf8" });
  assert.equal(kept.status, 2, kept.stderr);
  assert.match(kept.stderr, /not ported: replay gives incomplete/);
  assert.ok(!existsSync(join(dir, "reproit", "kept", `${id}.json`)));
});

void test("each failure kind still fails with answers until the fix", async () => {
  const dir = projectWithAppCode();
  const kinds = ["status", "exception", "logged"];
  const ids = await recorded(dir, kinds.map((kind) => [`/${kind}`, {}]));
  const all = kinds.map((kind) => ids.get(`POST /${kind}`) ?? "");
  for (const id of all) assert.equal(fix(dir, id).verdict, "still_fails", id);
  writeFileSync(join(dir, "v2"), "");
  const answered = all.map((id) => answer(dir, id));
  all.forEach((id, at) => assert.equal(fix(dir, id, answered[at]).verdict, "still_fails", id));
  writeFileSync(join(dir, "fixed"), "");
  all.forEach((id, at) => {
    assert.equal(fix(dir, id, answered[at]).verdict, "fixed", id);
    const kept = spawnSync(cli, ["keep", id, ...(answered[at] ?? [])], { cwd: dir, encoding: "utf8" });
    assert.equal(kept.status, 0, kept.stderr);
  });
  const checked = spawnSync(cli, ["check"], { cwd: dir, encoding: "utf8" });
  assert.equal(checked.status, 0, checked.stdout + checked.stderr);
  assert.match(checked.stdout, /3 checked, 0 failed/);
});
