// Shared steps of the compat tests. scripts/compat.mjs installs the library
// under test and then runs one of these tests, so `npm test` (test/*.test.ts)
// does not run them: their libraries are not dev dependencies.
import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import { existsSync, readdirSync, writeFileSync } from "node:fs";
import { createServer } from "node:net";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

import { localSink, readCapture } from "../keys.ts";
import { projectWithApp } from "../project.ts";

const sdk = join(dirname(fileURLToPath(import.meta.url)), "..", "..");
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

async function get(url: string, deadline: number): Promise<number> {
  for (;;) {
    try {
      return (await fetch(url)).status;
    } catch (error) {
      if (performance.now() > deadline) throw error;
      await new Promise((resolve) => setTimeout(resolve, 100));
    }
  }
}

/** Starts `test/fixtures/<fixture>` in record mode in a temporary project
 * with `packages` and `args`, requests `path`, replays the capture with the real CLI,
 * and returns the stored capture, opened. The replay must give `same`. */
export async function recordThenCheck(fixture: string, packages: string[], path: string, run: { args?: string[]; env?: Record<string, string> } = {}): Promise<string> {
  const args = run.args ?? [];
  assert.ok(existsSync(cli), `build the CLI first: ${cli}`);
  const dir = projectWithApp(packages);
  const app = join(dir, "test", "fixtures", fixture);
  writeFileSync(join(dir, "reproit.toml"), `[app]\nstart = "node ${[app.replaceAll("\\", "/"), ...args].join(" ")}"\n${localSink}`);
  const port = await freePort();
  const childEnv = { ...process.env, ...run.env, PORT: String(port), REPROIT_REVISION: "abcdef0", REPROIT_MODE: "record" };
  const child = spawn(process.execPath, [app, ...args], { cwd: dir, env: childEnv, stdio: ["ignore", "ignore", "inherit"] });
  try {
    assert.equal(await get(`http://127.0.0.1:${port}${path}`, performance.now() + 60_000), 200);
    const folder = join(dir, ".reproit", "captures");
    const captures = (): string[] => (existsSync(folder) ? readdirSync(folder).filter((name) => name.endsWith(".json")) : []);
    for (let attempt = 0; attempt < 200 && captures().length === 0; attempt += 1) {
      await new Promise((resolve) => setTimeout(resolve, 50));
    }
    const [file] = captures();
    assert.ok(file, "no capture");
    const result = spawnSync(cli, ["check", "--json", file.replace(/\.json$/, "")], { cwd: dir, encoding: "utf8" });
    const [verdict] = JSON.parse(result.stdout) as { verdict: string; detail: string }[];
    assert.equal(verdict?.verdict, "same", verdict?.detail);
    return await readCapture(join(folder, file));
  } finally {
    const exited = new Promise((resolve) => child.once("exit", resolve));
    if (child.exitCode === null && child.signalCode === null && child.kill()) await exited;
  }
}
