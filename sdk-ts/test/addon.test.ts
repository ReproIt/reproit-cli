// A missing engine addon (`npm install --omit=optional`, or node_modules
// from another platform) must not stop the app: the import works, one
// warning names the package and the fix, and nothing is hooked or recorded.
import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import { existsSync, rmSync } from "node:fs";
import { createServer } from "node:net";
import { join } from "node:path";
import { test } from "node:test";
import { pathToFileURL } from "node:url";

import { projectWithApp } from "./project.ts";

import { platform } from "../src/platform.ts";

const WARNING =
  `reproit: @reproit/sdk cannot find its engine addon for ${platform()}: the package ` +
  `@reproit/sdk-${platform()} is not installed. npm skips it when optional dependencies are ` +
  "omitted, or when node_modules comes from another platform. Run npm install " +
  "--include=optional in this project. Until then, nothing is recorded.";

/** The fixture project with the addon hidden: no native/ build, and no
 * platform package where the copied SDK looks. */
function withoutAddon(): string {
  const dir = projectWithApp();
  rmSync(join(dir, "native"), { recursive: true, force: true });
  return dir;
}

function env(mode: string | undefined): NodeJS.ProcessEnv {
  const vars: NodeJS.ProcessEnv = { ...process.env, REPROIT_REVISION: "abcdef0" };
  delete vars.REPROIT_MODE;
  return mode === undefined ? vars : { ...vars, REPROIT_MODE: mode };
}

async function freePort(): Promise<number> {
  return new Promise((resolve) => {
    const server = createServer().listen(0, "127.0.0.1", () => {
      const address = server.address();
      server.close(() => resolve(typeof address === "object" && address ? address.port : 0));
    });
  });
}

async function answers(port: number, child: { exitCode: number | null }): Promise<number[]> {
  const deadline = performance.now() + 30_000;
  while (performance.now() < deadline && child.exitCode === null) {
    try {
      const statuses = [];
      for (const path of ["/work", "/boom"]) statuses.push((await fetch(`http://127.0.0.1:${port}${path}`)).status);
      return statuses;
    } catch {
      await new Promise((resolve) => setTimeout(resolve, 100));
    }
  }
  return [];
}

for (const mode of [undefined, "record", "off"]) {
  void test(`without the addon the app runs and warns once (REPROIT_MODE=${mode ?? "unset"})`, async () => {
    const dir = withoutAddon();
    const port = await freePort();
    const app = join(dir, "test", "fixtures", "app.ts");
    const child = spawn(process.execPath, [app], { cwd: dir, env: { ...env(mode), PORT: String(port) } });
    let stderr = "";
    child.stderr.on("data", (chunk: Buffer) => (stderr += chunk.toString()));
    try {
      assert.deepEqual(await answers(port, child), [200, 500], `exit ${child.exitCode}: ${stderr}`);
    } finally {
      const exited = new Promise((resolve) => child.once("exit", resolve));
      if (child.exitCode === null && child.kill()) await exited;
    }
    const lines = stderr.split("\n").filter((line) => line.startsWith("reproit:"));
    assert.deepEqual(lines, [WARNING]);
    assert.ok(!existsSync(join(dir, ".reproit")), "nothing was recorded");
  });
}

void test("without the addon no hook is installed", () => {
  const dir = withoutAddon();
  const register = pathToFileURL(join(dir, "src", "register.ts")).href;
  // The hooks replace these: each must be the same function after the import.
  const hooked = "[Date.now, Math.random, setTimeout, globalThis.fetch, http.request, http.Server.prototype.listen]";
  const script =
    "const http = await import('node:http');" +
    `const before = ${hooked};` +
    `await import(${JSON.stringify(register)});` +
    `console.log(JSON.stringify(${hooked}.map((f, i) => f === before[i])));`;
  const ran = spawnSync(process.execPath, ["--input-type=module", "-e", script], { cwd: dir, env: env("record"), encoding: "utf8" });
  assert.equal(ran.status, 0, ran.stderr);
  assert.deepEqual(JSON.parse(ran.stdout), [true, true, true, true, true, true]);
  assert.equal(ran.stderr.trim(), WARNING);
});

void test("without the platform package, reproit run and the app warn once in total", () => {
  // Trial 10: `npm install --omit=optional` gave two warnings, one from the
  // launcher and one from the SDK in the app.
  const dir = withoutAddon();
  const launch = pathToFileURL(join(dir, "src", "launch.ts")).href;
  const register = pathToFileURL(join(dir, "src", "register.ts")).href;
  const app = [process.execPath, "--input-type=module", "-e", `await import(${JSON.stringify(register)});`];
  const script = `import { launch } from ${JSON.stringify(launch)}; launch(${JSON.stringify(["run", "--", ...app])});`;
  const ran = spawnSync(process.execPath, ["--input-type=module", "-e", script], { cwd: dir, env: env("record"), encoding: "utf8", timeout: 30_000 });
  assert.equal(ran.status, 0, ran.stderr);
  assert.equal(ran.stderr.trim(), WARNING);
});

void test("without the addon replay fails closed", () => {
  const dir = withoutAddon();
  const app = join(dir, "test", "fixtures", "app.ts");
  const ran = spawnSync(process.execPath, [app], { cwd: dir, env: env("replay"), encoding: "utf8", timeout: 30_000 });
  assert.equal(ran.status, 70, ran.stderr);
  assert.match(ran.stderr, /cannot find its engine addon/);
});
