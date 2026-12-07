// A missing platform package (trial 15: npm ci skipped it after a tarball
// did not match the lockfile) must not stop the app: the import works, one
// error line names the package and the fix, and nothing is hooked or
// recorded. The `reproit` command fails with the same message.
import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import { cpSync, existsSync, mkdirSync, rmSync, writeFileSync } from "node:fs";
import { createServer } from "node:net";
import { join } from "node:path";
import { test } from "node:test";
import { pathToFileURL } from "node:url";

import { projectWithApp } from "./project.ts";

import { missingPackage, platform } from "../src/platform.ts";
import { captureRequired } from "../src/required.ts";

const PACKAGE = `@reproit/sdk-${platform()}@0.1.0`;
const MESSAGE =
  `@reproit/sdk cannot run on ${platform()}: the package ${PACKAGE} is not installed. npm ` +
  "skips this optional package with only a warning when its tarball does not match the " +
  "lockfile or its download fails, and always with --omit=optional or a node_modules from " +
  `another platform. Fix: run npm install --save-optional ${PACKAGE}, commit package.json ` +
  "and package-lock.json, and install again without --omit=optional.";
const ERROR = `reproit: error: ${MESSAGE} The app runs, and nothing is recorded.`;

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
  void test(`without the addon the app runs and prints one error (REPROIT_MODE=${mode ?? "unset"})`, async () => {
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
    assert.deepEqual(stderr.split("\n").filter((line) => line.includes(PACKAGE)), [ERROR]);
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
  assert.equal(ran.stderr.trim(), ERROR);
});

void test("without the addon replay fails closed", () => {
  const dir = withoutAddon();
  const app = join(dir, "test", "fixtures", "app.ts");
  const ran = spawnSync(process.execPath, [app], { cwd: dir, env: env("replay"), encoding: "utf8", timeout: 30_000 });
  assert.equal(ran.status, 70, ran.stderr);
  assert.deepEqual(ran.stderr.split("\n").filter((line) => line.includes(PACKAGE)), [`reproit: ${MESSAGE}`]);
});

void test("the message names the package and the fix", () => {
  assert.equal(missingPackage(platform()), MESSAGE);
});

void test("without the addon an import of @reproit/sdk alone prints the one error", () => {
  const dir = withoutAddon();
  const index = pathToFileURL(join(dir, "src", "index.ts")).href;
  const script = `const sdk = await import(${JSON.stringify(index)}); console.log(sdk.mode());`;
  const ran = spawnSync(process.execPath, ["--input-type=module", "-e", script], { cwd: dir, env: env("record"), encoding: "utf8" });
  assert.equal(ran.status, 0, ran.stderr);
  assert.equal(ran.stderr, `${ERROR}\n`);
});

void test("without the platform package `reproit init --check` fails with the message", () => {
  const dir = withoutAddon();
  // The published bin file, with dist/ pointing at the sources.
  cpSync(join(import.meta.dirname, "..", "bin"), join(dir, "bin"), { recursive: true });
  mkdirSync(join(dir, "dist"));
  writeFileSync(join(dir, "dist", "launch.js"), 'export * from "../src/launch.ts";\n');
  const ran = spawnSync(process.execPath, [join(dir, "bin", "reproit.js"), "init", "--check"], { cwd: dir, encoding: "utf8", timeout: 30_000 });
  assert.equal(ran.status, 1, ran.stderr);
  assert.equal(ran.stderr, `reproit: error: ${MESSAGE}\n`);
});

// Decision 267 (trial 26): `[capture] required = true` stops the start
// without the addon too, with the line and exit code of the engine.
const REQUIRED = `reproit: [capture] required is set, so the app does not start with capture off: ${MESSAGE.replace(/\.$/, "")}. To run without capture, set REPROIT_MODE=off`;

for (const mode of [undefined, "record"]) {
  void test(`without the addon capture required stops the start (REPROIT_MODE=${mode ?? "unset"})`, () => {
    const dir = withoutAddon();
    writeFileSync(join(dir, "reproit.toml"), '[app]\nstart = "node app.ts"\n\n[capture]\nrequired = true\n');
    const app = join(dir, "test", "fixtures", "app.ts");
    const ran = spawnSync(process.execPath, [app], { cwd: dir, env: env(mode), encoding: "utf8", timeout: 30_000 });
    assert.equal(ran.status, 78, ran.stderr);
    assert.equal(ran.stderr, `${REQUIRED}\n`);
  });
}

void test("without the addon capture required reads REPROIT_CONFIG", () => {
  const dir = withoutAddon();
  const config = join(dir, "deploy.toml");
  writeFileSync(config, "[capture]\nrequired = true\n");
  const app = join(dir, "test", "fixtures", "app.ts");
  const ran = spawnSync(process.execPath, [app], { cwd: dir, env: { ...env("record"), REPROIT_CONFIG: config }, encoding: "utf8", timeout: 30_000 });
  assert.equal(ran.status, 78, ran.stderr);
  assert.equal(ran.stderr, `${REQUIRED}\n`);
});

for (const [name, config, mode] of [
  ["REPROIT_MODE=off", "[capture]\nrequired = true\n", "off"],
  ["required = false", "[capture]\nrequired = false\n", "record"],
] as const) {
  void test(`without the addon and ${name} the app runs with the one error`, async () => {
    const dir = withoutAddon();
    writeFileSync(join(dir, "reproit.toml"), config);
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
    assert.deepEqual(stderr.split("\n").filter((line) => line.startsWith("reproit:")), [ERROR]);
  });
}

void test("the read of [capture] required follows the engine's raw rule", () => {
  const asks = [
    "[capture]\nrequired = true",
    '[capture]\nrequired = "yes"',
    "[capture]\nrequired = true\nunknown = 1",
    "[capture] # the request\n  required=true # set by init",
    '[ "capture" ]\r\nrequired = true\r\n',
    "capture.required = true",
    "capture = { error_logs = true, required = true }",
    "[capture\nnot toml\n[capture]\nrequired = 1",
  ];
  const none = [
    "",
    "[capture]\nrequired = false",
    "[capture]\nrequired = false # set by init",
    "[capture]\nerror_logs = true",
    "[sink]\nrequired = true",
    "[capture]\n[sink]\nrequired = true",
    "# [capture]\n# required = true",
    "[[capture]]\nrequired = true",
    "capture = { required = false }",
  ];
  for (const text of asks) assert.equal(captureRequired(text), true, text);
  for (const text of none) assert.equal(captureRequired(text), false, text);
});
