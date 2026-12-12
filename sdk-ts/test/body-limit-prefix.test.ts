// Trial 69 (decision 434): a request that Fastify refuses from its length
// (413) comes before a failure. The capture masks the part of the body that
// Fastify read into one value of 41 bytes. Replay sent only those, so Fastify
// parsed them and took another path, and the failure diverged at a clock read.
// Replay now sends spaces up to the declared length. Needs
// `npm run build:native`.
import assert from "node:assert/strict";
import { type ChildProcess, spawn, spawnSync } from "node:child_process";
import { existsSync, readdirSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

import { localSink, readCapture } from "./keys.ts";
import { appPort } from "./port.ts";
import { killApp, projectWithApp } from "./project.ts";

const here = dirname(fileURLToPath(import.meta.url));
const target = process.env.CARGO_TARGET_DIR ?? join(here, "..", "..", "target");
const cli = join(target, "debug", process.platform === "win32" ? "reproit.exe" : "reproit");
// Every wait has a limit.
const REQUEST_MS = 30_000;
const CLI_MS = 300_000;
const START_ATTEMPTS = 600;
const CAPTURE_ATTEMPTS = 200;
/** Above the limit of 1024 bytes, and JSON that the cut makes invalid, as Fastify reads it. */
const LARGE = `{"note":"${"a".repeat(8 * 1024)}`;

const pause = (ms: number): Promise<void> => new Promise((resolve) => setTimeout(resolve, ms));

/** Records the refused request and then the failure, and returns the project and the failure capture. */
async function record(): Promise<{ dir: string; id: string; prefix: string[] }> {
  assert.ok(existsSync(cli), `build the CLI first: ${cli}`);
  const dir = projectWithApp(["fastify"]);
  const app = join(dir, "test", "fixtures", "limit-fastify.ts");
  writeFileSync(join(dir, "reproit.toml"), `[app]\nstart = "node ${app.replaceAll("\\", "/")}"\n${localSink}`);
  const listen = appPort(dir);
  const env = { ...process.env, ...listen.env, REPROIT_REVISION: "abcdef0", REPROIT_MODE: "record" };
  const child: ChildProcess = spawn(process.execPath, [app], { cwd: dir, env, stdio: ["ignore", "ignore", "inherit"] });
  try {
    const port = await listen.port(child);
    const send = (path: string, init: RequestInit = {}): Promise<Response> =>
      fetch(`http://127.0.0.1:${port}${path}`, { ...init, signal: AbortSignal.timeout(REQUEST_MS) });
    for (let attempt = 0; attempt < START_ATTEMPTS && child.exitCode === null; attempt += 1) {
      if ((await send("/ready").catch(() => null))?.ok) break;
      await pause(100);
    }
    const json = { method: "POST", headers: { "content-type": "application/json" } };
    assert.equal((await send("/orders", { ...json, body: LARGE })).status, 413);
    assert.equal((await send("/orders", { ...json, body: '{"sku":"A-1"}' })).status, 503);
    const folder = join(dir, ".reproit", "captures");
    for (let attempt = 0; attempt < CAPTURE_ATTEMPTS; attempt += 1) {
      const files = existsSync(folder) ? readdirSync(folder).filter((f) => f.startsWith("f-") && f.endsWith(".json")) : [];
      for (const file of files) {
        const capture = JSON.parse(await readCapture(join(folder, file))) as { prefix: { name: string }[] };
        return { dir, id: file.slice(0, -5), prefix: capture.prefix.map((op) => op.name) };
      }
      await pause(50);
    }
    throw new Error(`no failure capture in ${folder}`);
  } finally {
    await killApp(child);
  }
}

function reproit(dir: string, ...args: string[]): string {
  const result = spawnSync(cli, args, { cwd: dir, encoding: "utf8", timeout: CLI_MS });
  if (result.error) throw new Error(`reproit ${args.join(" ")} (limit ${CLI_MS} ms): ${result.error.message}`);
  const out = result.stdout + result.stderr;
  console.log(`reproit ${args.join(" ")}: ${out.trim()}`);
  return out;
}

void test("a refused body before a failure replays at its declared length", { timeout: 900_000 }, async () => {
  const { dir, id, prefix } = await record();
  assert.ok(prefix.includes("POST /orders"), `the refused request is in the prefix: ${prefix.join(", ")}`);
  let out = reproit(dir, id);
  assert.match(out, /still_fails \(recorded\)/, out);
  // The refused request replays as refused, so replay ends no operation.
  assert.doesNotMatch(out, /h\d+ \(POST \/orders\)/, out);
  writeFileSync(join(dir, "fixed"), "");
  out = reproit(dir, id);
  assert.match(out, /fixed \(recorded\)/, out);
  out = reproit(dir, "keep", id);
  assert.match(out, / fixed/, out);
  out = reproit(dir, "check");
  assert.match(out, /ok {3}fixed/, out);
});
