// Decision 260: a fix that adds a route makes new clock and random reads in
// the startup. Fastify reads both for each route that it adds, and pino
// stamps each line (trial 21). The startup gives such a read the latest
// recorded clock value or seeded bytes, so the fix gives `fixed` after the
// `still_fails` proof, and `keep` and `check` pass. Needs
// `npm run build:native`.
import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import { existsSync, readdirSync, writeFileSync } from "node:fs";
import { createServer } from "node:net";
import { dirname, join } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

import { localSink, readCapture } from "./keys.ts";
import { killApp, projectWithApp } from "./project.ts";

const sdk = join(dirname(fileURLToPath(import.meta.url)), "..");
const exe = process.platform === "win32" ? "reproit.exe" : "reproit";
const cli = join(process.env.CARGO_TARGET_DIR ?? join(sdk, "..", "target"), "debug", exe);
// Every wait has a limit, so a silent app or CLI fails the test.
const WAIT_MS = 60_000;
const CLI_MS = 300_000;

interface Report {
  verdict: string;
  detail: string;
}

async function freePort(): Promise<number> {
  return new Promise((resolve) => {
    const server = createServer().listen(0, "127.0.0.1", () => {
      const address = server.address();
      server.close(() => resolve(typeof address === "object" && address ? address.port : 0));
    });
  });
}

/** Records GET /half/3 with `fixture`, and returns the project and the ID
 * of the failure capture. */
async function recorded(fixture: string): Promise<{ dir: string; id: string }> {
  assert.ok(existsSync(cli), `build the CLI first: ${cli}`);
  const dir = projectWithApp(["pino"]);
  const app = join(dir, "test", "fixtures", fixture);
  writeFileSync(join(dir, "reproit.toml"), `[app]\nstart = "node ${app.replaceAll("\\", "/")}"\n${localSink}`);
  const port = await freePort();
  const env = { ...process.env, PORT: String(port), REPROIT_REVISION: "abcdef0", REPROIT_MODE: "record" };
  const child = spawn(process.execPath, [app], { cwd: dir, env, stdio: ["ignore", "ignore", "inherit"] });
  try {
    const deadline = performance.now() + WAIT_MS;
    for (;;) {
      const response = await fetch(`http://127.0.0.1:${port}/half/3`).catch(() => null);
      if (response) break;
      if (performance.now() > deadline || child.exitCode !== null) throw new Error("the app did not serve");
      await new Promise((resolve) => setTimeout(resolve, 100));
    }
    const captures = join(dir, ".reproit", "captures");
    while (performance.now() < deadline) {
      const files = existsSync(captures) ? readdirSync(captures).filter((f) => f.endsWith(".json")) : [];
      for (const file of files) {
        const capture = JSON.parse(await readCapture(join(captures, file))) as { id: string; label: string };
        if (capture.label === "failure") return { dir, id: capture.id };
      }
      await new Promise((resolve) => setTimeout(resolve, 50));
    }
    throw new Error(`no failure capture in ${captures}`);
  } finally {
    await killApp(child);
  }
}

function reproit(dir: string, args: string[]): { status: number | null; stdout: string; stderr: string } {
  return spawnSync(cli, args, { cwd: dir, encoding: "utf8", timeout: CLI_MS });
}

function fix(dir: string, id: string): Report {
  const result = reproit(dir, ["--json", "fix", id]);
  assert.equal(result.status, 0, result.stderr);
  return JSON.parse(result.stdout) as Report;
}

for (const fixture of ["routes-fastify.ts", "routes-express.ts"]) {
  void test(`${fixture}: a fix that adds a route is fixed`, { timeout: 900_000 }, async () => {
    const { dir, id } = await recorded(fixture);
    const before = fix(dir, id);
    assert.equal(before.verdict, "still_fails", before.detail);
    writeFileSync(join(dir, "fixed"), "");
    const after = fix(dir, id);
    assert.equal(after.verdict, "fixed", after.detail);
    assert.match(after.detail, /new startup clock or random reads: [1-9]/);
    const kept = reproit(dir, ["keep", id]);
    assert.equal(kept.status, 0, kept.stdout + kept.stderr);
    const checked = reproit(dir, ["check"]);
    assert.equal(checked.status, 0, checked.stdout + checked.stderr);
    assert.match(checked.stdout, /1 checked, 0 failed/);
  });
}
