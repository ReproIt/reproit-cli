// Record mode needs REPROIT_REDACT_KEY (decision 222), or the file that
// REPROIT_REDACT_KEY_FILE names (decision 250). Without a valid key
// the app runs, one line says why record mode is off, and nothing is
// recorded or journaled. With the key the same run records, so the empty
// folders are not a test that sees too little. Needs `npm run build:native`.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { existsSync, readdirSync, writeFileSync } from "node:fs";
import { createServer } from "node:net";
import { join } from "node:path";
import { test } from "node:test";

import { identity as privateKey, localConfig, redactKey } from "./keys.ts";
import { killApp, projectWithApp } from "./project.ts";

const HOW =
  "Set it to a random secret of 32 or more bytes, for example from `openssl rand -hex 32`, " +
  "or set REPROIT_REDACT_KEY_FILE to the mask key file of `reproit init`";
const off = (problem: string): string => `reproit: record mode is off: REPROIT_REDACT_KEY ${problem}. ${HOW}`;

const pause = (ms: number): Promise<void> => new Promise((resolve) => setTimeout(resolve, ms));

async function freePort(): Promise<number> {
  return new Promise((resolve) => {
    const server = createServer().listen(0, "127.0.0.1", () => {
      const address = server.address();
      server.close(() => resolve(typeof address === "object" && address ? address.port : 0));
    });
  });
}

/** The statuses of `/work` and `/boom`, when the app answers in 30 s. */
async function answers(port: number, child: { exitCode: number | null }): Promise<number[]> {
  const deadline = performance.now() + 30_000;
  while (performance.now() < deadline && child.exitCode === null) {
    try {
      const statuses = [];
      for (const path of ["/work", "/boom"]) statuses.push((await fetch(`http://127.0.0.1:${port}${path}`)).status);
      return statuses;
    } catch {
      await pause(100);
    }
  }
  return [];
}

/** The names in `folder`, or none when it does not exist. */
const names = (folder: string): string[] => (existsSync(folder) ? readdirSync(folder) : []);

/** Runs the fixture app in record mode with `key` (undefined: not set) and
 * sends a success and a failure. `keyFile` is the text of a file that
 * REPROIT_REDACT_KEY_FILE names. Returns the project and the app's stderr. */
async function run(
  key: string | undefined,
  recorded: (dir: string) => boolean,
  privateKey?: string,
  keyFile?: string,
): Promise<{ dir: string; stderr: string }> {
  const dir = projectWithApp();
  writeFileSync(join(dir, "reproit.toml"), localConfig);
  const port = await freePort();
  const env: NodeJS.ProcessEnv = { ...process.env, PORT: String(port), REPROIT_REVISION: "abcdef0",
    REPROIT_MODE: "record", REPROIT_JOURNAL_DIR: join(dir, "journal"), REPROIT_REDACT_KEY: key };
  if (key === undefined) delete env.REPROIT_REDACT_KEY;
  delete env.REPROIT_REDACT_KEY_FILE;
  if (keyFile !== undefined) {
    env.REPROIT_REDACT_KEY_FILE = join(dir, "redact-key");
    writeFileSync(env.REPROIT_REDACT_KEY_FILE, keyFile);
  }
  delete env.REPROIT_PRIVATE_KEY;
  if (privateKey !== undefined) env.REPROIT_PRIVATE_KEY = privateKey;
  const app = join(dir, "test", "fixtures", "app.ts");
  const child = spawn(process.execPath, [app], { cwd: dir, env, stdio: ["ignore", "ignore", "pipe"] });
  let stderr = "";
  child.stderr.on("data", (chunk: Buffer) => (stderr += chunk.toString()));
  try {
    assert.deepEqual(await answers(port, child), [200, 500], `exit ${child.exitCode}: ${stderr}`);
    // A capture is written after the answer. Wait for it, up to 5 s.
    for (let attempt = 0; attempt < 50 && !recorded(dir); attempt += 1) await pause(100);
  } finally {
    await killApp(child);
  }
  return { dir, stderr };
}

void test("with REPROIT_REDACT_KEY the fixture app records and journals", async () => {
  const captured = (dir: string): boolean => names(join(dir, ".reproit", "captures")).length > 0;
  const { dir, stderr } = await run(redactKey, captured);
  assert.ok(captured(dir), `no capture: ${stderr}`);
  assert.ok(names(join(dir, "journal")).length > 0, "no journal file");
  assert.ok(!stderr.includes("REPROIT_REDACT_KEY"), stderr);
  assert.ok(!stderr.includes("REPROIT_PRIVATE_KEY"), stderr);
});

// Decision 250: a mounted secret file gives the key, with no key in the environment.
void test("with REPROIT_REDACT_KEY_FILE the fixture app records", async () => {
  const captured = (dir: string): boolean => names(join(dir, ".reproit", "captures")).length > 0;
  const { dir, stderr } = await run(undefined, captured, undefined, `${redactKey}\n`);
  assert.ok(captured(dir), `no capture: ${stderr}`);
  assert.ok(!stderr.includes("REPROIT_REDACT_KEY"), stderr);
});

// Decision 231: the private key opens every capture, so an app that holds it
// gets one warning from the engine. It still records.
void test("with REPROIT_PRIVATE_KEY in the app, one warning, and the app still records", async () => {
  const captured = (dir: string): boolean => names(join(dir, ".reproit", "captures")).length > 0;
  const { dir, stderr } = await run(redactKey, captured, privateKey);
  const warning =
    "reproit: REPROIT_PRIVATE_KEY is set, but the app must not hold it: it opens every capture. " +
    "Remove it from the app environment, and keep it only where you run `reproit fix`. Recording continues.";
  assert.deepEqual(stderr.split("\n").filter((line) => line.includes("PRIVATE_KEY")), [warning]);
  assert.ok(!stderr.includes(privateKey), "the warning never shows the key");
  assert.ok(captured(dir), `no capture: ${stderr}`);
});

const bad: [string, string | undefined, string][] = [
  ["missing", undefined, "is not set"],
  ["empty", "", "is empty"],
  ["31 bytes", "k".repeat(31), "has 31 bytes, below 32"],
];
for (const [name, key, problem] of bad) {
  void test(`record mode with the key ${name} is off: the app answers, nothing is written`, async () => {
    // The wait ends at once when something is written, else after 5 s.
    const { dir, stderr } = await run(key, (at) => existsSync(join(at, ".reproit")) || existsSync(join(at, "journal")));
    // Express prints the stack of /boom. Only the SDK lines and the key count.
    const lines = stderr.split("\n").filter((line) => line.startsWith("reproit") || line.includes("REDACT_KEY"));
    assert.deepEqual(lines, [off(problem)]);
    assert.deepEqual(names(join(dir, ".reproit", "captures")), [], "no capture");
    assert.ok(!existsSync(join(dir, ".reproit")), "nothing in the local store");
    assert.deepEqual(names(join(dir, "journal")), [], "no journal");
  });
}
