// Trial 30 in Node.js (decision 291). A route allocates until a 256 MiB
// cgroup limit gives a `memory_pressure` capture. Replay gives the app the
// recorded limit, so the unchanged app gives `still_fails` within the
// replay bound on a host with no limit. A fix that stops at a bound and
// answers 503 gives `different_failure`, `keep --expect-failure` keeps it,
// and `check` passes until the fix is reverted. Needs `npm run build:native`.
import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import { existsSync, mkdirSync, readdirSync, rmSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

import { localSink, readCapture } from "./keys.ts";
import { appPort } from "./port.ts";
import { killApp, projectWithApp } from "./project.ts";

const sdk = join(dirname(fileURLToPath(import.meta.url)), "..");
const target = process.env.CARGO_TARGET_DIR ?? join(sdk, "..", "target");
const cli = join(target, "debug", process.platform === "win32" ? "reproit.exe" : "reproit");
const LIMIT_BYTES = 256 * 1024 * 1024;
/** The CLI ends a target after 60 s, and a replay that reaches the limit
 * ends well before. */
const REPLAY_BOUND_MS = 60_000;
const WAIT_MS = 30_000;
const CLI_MS = 300_000;

function reproit(dir: string, ...args: string[]): { status: number | null; stdout: string; out: string } {
  const result = spawnSync(cli, args, { cwd: dir, encoding: "utf8", timeout: CLI_MS });
  if (result.error) throw new Error(`reproit ${args.join(" ")}: ${result.error.message}`);
  return { status: result.status, stdout: result.stdout, out: result.stdout + result.stderr };
}

function fixVerdict(dir: string, id: string): { verdict: string; detail: string } {
  const fixed = reproit(dir, id, "--no-sandbox", "--json");
  const found = JSON.parse(fixed.stdout || "{}") as { verdict?: string; detail?: string };
  assert.ok(found.verdict, `no verdict: ${fixed.out}`);
  return { verdict: found.verdict, detail: found.detail ?? "" };
}

/** Records GET /grow under the test cgroup, and returns the capture ID. */
async function recordPressure(dir: string): Promise<string> {
  const group = join(dir, "cgroup");
  mkdirSync(group);
  writeFileSync(join(group, "memory.max"), `${LIMIT_BYTES}\n`);
  writeFileSync(join(group, "memory.current"), "0\n");
  const listen = appPort(dir);
  const env = { ...process.env, ...listen.env, REPROIT_REVISION: "abcdef0", REPROIT_MODE: "record", REPROIT_MEMORY_CGROUP: group };
  const app = join(dir, "test", "fixtures", "grow.ts");
  const child = spawn(process.execPath, [app], { cwd: dir, env, stdio: ["ignore", "ignore", "inherit"] });
  const requests = new AbortController();
  try {
    const port = await listen.port(child);
    fetch(`http://127.0.0.1:${port}/grow`, { signal: requests.signal }).catch(() => undefined);
    const folder = join(dir, ".reproit", "captures");
    const deadline = Date.now() + WAIT_MS;
    for (;;) {
      const files = existsSync(folder) ? readdirSync(folder).filter((f) => f.endsWith(".json")) : [];
      if (files.length > 0) {
        assert.equal(files.length, 1, files.join(", "));
        const capture = JSON.parse(await readCapture(join(folder, files[0]!))) as { id: string; crash?: object; target: { name: string } };
        assert.equal(capture.target.name, "GET /grow");
        assert.match(JSON.stringify(capture.crash), /"source":"memory_pressure"/);
        assert.match(JSON.stringify(capture.crash), /"memory_limit_bytes":268435456/);
        return capture.id;
      }
      assert.ok(Date.now() < deadline, "no memory pressure capture");
      await new Promise((resolve) => setTimeout(resolve, 100));
    }
  } finally {
    requests.abort();
    await killApp(child, "SIGKILL");
  }
}

// Linked packages hold every database driver of the SDK. The SDK loads a
// driver only when the app does, so the verdicts do not depend on them.
for (const held of ["copied", "linked"] as const) {
  void test(`a memory pressure crash replays under its recorded limit and a bounded 503 is kept (${held} packages)`, { timeout: 900_000 }, async () => {
    assert.ok(existsSync(cli), `build the CLI first: ${cli}`);
    const dir = projectWithApp([], held);
    const app = join(dir, "test", "fixtures", "grow.ts").replaceAll("\\", "/");
    writeFileSync(join(dir, "reproit.toml"), `[app]\nstart = "node ${app}"\n${localSink}`);
    const id = await recordPressure(dir);
    const started = Date.now();
    const unchanged = fixVerdict(dir, id);
    assert.equal(unchanged.verdict, "still_fails", unchanged.detail);
    assert.ok(Date.now() - started < REPLAY_BOUND_MS, `${Date.now() - started} ms`);
    assert.match(unchanged.detail, /memory pressure: peak memory \d+ bytes reached 90% of the recorded limit of 268435456 bytes/);
    const fixed = join(dir, "fixed");
    writeFileSync(fixed, "");
    assert.equal(fixVerdict(dir, id).verdict, "different_failure");
    const kept = reproit(dir, "keep", id, "--expect-failure", "--no-sandbox");
    const pinned = "fixed (expected failure: status 503";
    assert.ok(kept.status === 0 && kept.out.includes(pinned), kept.out);
    const checked = reproit(dir, "check", "--no-sandbox");
    assert.ok(checked.status === 0 && checked.out.includes(pinned), checked.out);
    rmSync(fixed);
    const reverted = reproit(dir, "check", "--no-sandbox");
    assert.ok(reverted.status !== 0 && reverted.out.includes("FAIL still_fails"), reverted.out);
  });
}
