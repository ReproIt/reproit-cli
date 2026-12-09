// Decision 331 (trial 53): an app that runs a helper HTTP server in the same
// process. Replay sent each operation to the first server that called
// `listen`, the helper, which answered 200, so a route that always throws
// replayed as `incomplete (recorded): status 200`. Replay now sends it to
// the server of the SDK middleware. Needs `npm run build:native`.
import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import { existsSync, readdirSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

import { localSink, readCapture } from "./keys.ts";
import { appPort } from "./port.ts";
import { killApp, projectWithApp } from "./project.ts";

const sdk = join(dirname(fileURLToPath(import.meta.url)), "..");
const exe = process.platform === "win32" ? "reproit.exe" : "reproit";
const cli = join(process.env.CARGO_TARGET_DIR ?? join(sdk, "..", "target"), "debug", exe);
const WAIT_MS = 60_000;
const CLI_MS = 300_000;

interface Stored {
  id: string;
  label: string;
  target: { name: string };
  expected: { status: number };
}

/** Records `route` with `fixture`, and returns the project and the failure
 * capture. */
async function recorded(fixture: string, helperFirst: boolean, route: string, status: number): Promise<{ dir: string; capture: Stored }> {
  assert.ok(existsSync(cli), `build the CLI first: ${cli}`);
  const dir = projectWithApp();
  if (helperFirst) writeFileSync(join(dir, "helper-first"), "");
  const app = join(dir, "test", "fixtures", fixture);
  writeFileSync(join(dir, "reproit.toml"), `[app]\nstart = "node ${app.replaceAll("\\", "/")}"\n${localSink}`);
  const listen = appPort(dir);
  const env = { ...process.env, ...listen.env, REPROIT_REVISION: "abcdef0", REPROIT_MODE: "record" };
  const child = spawn(process.execPath, [app], { cwd: dir, env, stdio: ["ignore", "ignore", "inherit"] });
  try {
    const port = await listen.port(child);
    const response = await fetch(`http://127.0.0.1:${port}${route}`);
    assert.equal(response.status, status);
    const captures = join(dir, ".reproit", "captures");
    const deadline = performance.now() + WAIT_MS;
    while (performance.now() < deadline) {
      const files = existsSync(captures) ? readdirSync(captures).filter((f) => f.endsWith(".json")) : [];
      for (const file of files) {
        const capture = JSON.parse(await readCapture(join(captures, file))) as Stored;
        if (capture.label === "failure") return { dir, capture };
      }
      await new Promise((resolve) => setTimeout(resolve, 50));
    }
    throw new Error(`no failure capture in ${captures}`);
  } finally {
    await killApp(child);
  }
}

const cases = [
  ["helper-fastify.ts", false, "/debug/throw", 500],
  ["helper-fastify.ts", true, "/debug/throw", 500],
  ["helper-express.ts", true, "/debug/throw", 500],
] as const;

for (const [fixture, helperFirst, route, status] of cases) {
  const when = helperFirst ? "before" : "after";
  void test(`${fixture}: GET ${route} replays on the app server, with a helper server that listens ${when} the middleware`, { timeout: 600_000 }, async () => {
    const { dir, capture } = await recorded(fixture, helperFirst, route, status);
    assert.equal(capture.target.name, `GET ${route}`);
    assert.equal(capture.expected.status, status);
    const result = spawnSync(cli, ["--json", "fix", capture.id], { cwd: dir, encoding: "utf8", timeout: CLI_MS });
    assert.equal(result.status, 0, result.stderr);
    const report = JSON.parse(result.stdout) as { verdict: string; detail: string };
    assert.equal(report.verdict, "still_fails", report.detail);
  });
}
