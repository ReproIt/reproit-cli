// Records real requests to the fixture app, then replays each capture with
// the real CLI inside the sandbox. Needs `cargo build -p reproit-cli` and
// `npm run build:native`.
import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import { existsSync, mkdtempSync, readdirSync, readFileSync, writeFileSync } from "node:fs";
import { createServer } from "node:net";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

const here = dirname(fileURLToPath(import.meta.url));
const exe = process.platform === "win32" ? "reproit.exe" : "reproit";
const cli = join(here, "..", "..", "target", "debug", exe);

async function freePort(): Promise<number> {
  return new Promise((resolve) => {
    const server = createServer().listen(0, "127.0.0.1", () => {
      const address = server.address();
      server.close(() => resolve(typeof address === "object" && address ? address.port : 0));
    });
  });
}

async function waitForCaptures(dir: string, count: number): Promise<string[]> {
  const captures = join(dir, ".reproit", "captures");
  for (let attempt = 0; attempt < 200; attempt += 1) {
    const files = existsSync(captures) ? readdirSync(captures).filter((f) => f.endsWith(".json")) : [];
    if (files.length >= count) return files.map((f) => f.replace(/\.json$/, ""));
    await new Promise((resolve) => setTimeout(resolve, 50));
  }
  throw new Error(`fewer than ${count} captures in ${captures}`);
}

async function recordThenReplay(framework: string): Promise<void> {
  assert.ok(existsSync(cli), `build the CLI first: ${cli}`);
  const dir = mkdtempSync(join(tmpdir(), `reproit-sdk-${framework}-`));
  const app = join(here, "fixtures", "app.ts");
  writeFileSync(join(dir, "reproit.toml"), `[app]\nstart = "node ${app.replaceAll("\\", "/")} ${framework}"\n`);
  const port = await freePort();
  const env = { ...process.env, PORT: String(port), FIXTURE_SECRET: "fixture-secret-value", REPROIT_REVISION: "abcdef0", REPROIT_MODE: "record" };
  const child = spawn(process.execPath, [app, framework], { cwd: dir, env, stdio: "ignore" });
  try {
    let statuses: number[] = [];
    for (let attempt = 0; attempt < 100 && statuses.length === 0; attempt += 1) {
      try {
        statuses = [];
        for (const path of ["/work", "/boom", "/check"]) statuses.push((await fetch(`http://127.0.0.1:${port}${path}`)).status);
      } catch {
        statuses = [];
        await new Promise((resolve) => setTimeout(resolve, 100));
      }
    }
    assert.deepEqual(statuses, [200, 500, 200]);
    const ids = await waitForCaptures(dir, 3);
    const stored = ids.map((id) => readFileSync(join(dir, ".reproit", "captures", `${id}.json`), "utf8")).join("");
    assert.ok(!stored.includes("fixture-secret-value"), "an environment value leaked");
    const result = spawnSync(cli, ["check", "--json", ...ids], { cwd: dir, encoding: "utf8" });
    const verdicts = JSON.parse(result.stdout) as { route: string; label: string; verdict: string; detail: string }[];
    for (const verdict of verdicts) {
      const want = verdict.label === "failure" ? "still_fails" : "same";
      assert.equal(verdict.verdict, want, `${verdict.route}: ${verdict.detail}`);
    }
    assert.equal(verdicts.length, 3);
  } finally {
    child.kill();
  }
}

void test("express: record, then replay each capture", async () => recordThenReplay("express"));
void test("fastify: record, then replay each capture", async () => recordThenReplay("fastify"));
